use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::diff::{
    has_significant_change, patch_changed_only_by_inverted_luma_transform,
    patch_changed_only_by_luma_transform, region_patch_signature, sample_background_patch,
    sample_text_block_style,
};
use crate::identity::{
    classify_observation, is_same_source_text, normalize_source_text, ObservationRelation,
};
use crate::layout::compute_smart_placement;
use crate::scene::{
    ContentRev, Displayed, Epoch, Fence, GroupId, ObservedBlock, PendingTranslation,
    PlacedSlotGeometry, PresentationStyle, SceneSlot, SlotContent, SlotId, SourceIdentity,
};
use crate::trace::{hash_text, item_summaries, TraceEventKind, TraceRelationSummary};
use crate::types::{
    boxes_overlap, BackgroundGradient, BackgroundPatch, DialogueBlock, Frame, MaskMode,
    OcclusionMode, OverlayItem, Rect, RenderPlan, TextBlockStyle,
};
use crate::vn_layout::{BlockRole, ClassifiedBlock};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub source_lang: String,
    pub target_lang: String,
    pub occlusion_mode: OcclusionMode,
    pub absence_threshold: u32,
    pub choice_absence_threshold: u32,
    pub retry_backoff: Duration,
    pub scan_offset: (i32, i32),
    pub scan_w: u32,
    pub scan_h: u32,
    pub mon_w: u32,
    pub mon_h: u32,
}

#[derive(Debug, Clone)]
pub struct SlotTranslationRequest {
    pub fence: Fence,
    pub group_id: Option<GroupId>,
    pub block: DialogueBlock,
    pub role: BlockRole,
    pub context_blocks: Vec<DialogueBlock>,
    pub classified_blocks: Vec<ClassifiedBlock>,
    pub viewport_height: i32,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    OcrObserved {
        epoch: Epoch,
        blocks: Vec<ObservedBlock>,
        viewport_w: i32,
        viewport_h: i32,
    },
    TranslationCompleted {
        fence: Fence,
        translation: String,
        speaker: Option<String>,
    },
    TranslationFailed {
        fence: Fence,
        reason: String,
    },
    WindowMoved {
        scan_offset: (i32, i32),
        mon_w: u32,
        mon_h: u32,
    },
    WindowResized {
        scan_offset: (i32, i32),
        scan_w: u32,
        scan_h: u32,
        mon_w: u32,
        mon_h: u32,
    },
    OcclusionChanged {
        occluding_rects: Vec<Rect>,
        target_focused: bool,
    },
    PausedChanged {
        paused: bool,
    },
    CaptureLost,
    Tick,
}

#[derive(Debug, Clone)]
pub enum EngineEffect {
    RequestTranslation(SlotTranslationRequest),
    CancelTranslation(Fence),
    CancelEpoch(Epoch),
    Present(RenderPlan),
    RecordTurn {
        speaker: Option<String>,
        source: String,
        translation: String,
    },
}

#[derive(Debug, Clone)]
pub struct SceneEngine {
    config: EngineConfig,
    epoch: Epoch,
    next_slot_id: u64,
    next_group_id: u64,
    next_content_rev: u64,
    slots: Vec<SceneSlot>,
    paused: bool,
    occluding_rects: Vec<Rect>,
    target_focused: bool,
    last_plan: Option<RenderPlan>,
    last_observed: Vec<ObservedBlock>,
    last_observed_blocks: Vec<DialogueBlock>,
    last_classified_blocks: Vec<ClassifiedBlock>,
    last_viewport_h: i32,
    slot_seen_patches: HashMap<SlotId, Vec<u8>>,
    slot_latest_patches: HashMap<SlotId, Vec<u8>>,
    last_absent: HashSet<SlotId>,
    trace_enabled: bool,
    trace_buffer: Vec<TraceEventKind>,
}

impl SceneEngine {
    pub fn new(config: EngineConfig) -> Self {
        let last_viewport_h = config.scan_h as i32;
        let initial_plan = RenderPlan::visible(
            1,
            Vec::new(),
            Vec::new(),
            config.scan_offset,
            Vec::new(),
        );
        Self {
            config,
            epoch: Epoch(1),
            next_slot_id: 1,
            next_group_id: 1,
            next_content_rev: 1,
            slots: Vec::new(),
            paused: false,
            occluding_rects: Vec::new(),
            target_focused: true,
            last_plan: Some(initial_plan),
            last_observed: Vec::new(),
            last_observed_blocks: Vec::new(),
            last_classified_blocks: Vec::new(),
            last_viewport_h,
            slot_seen_patches: HashMap::new(),
            slot_latest_patches: HashMap::new(),
            last_absent: HashSet::new(),
            trace_enabled: false,
            trace_buffer: Vec::new(),
        }
    }

    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    pub fn slots(&self) -> &[SceneSlot] {
        &self.slots
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_trace_enabled(&mut self, enabled: bool) {
        self.trace_enabled = enabled;
        if !enabled {
            self.trace_buffer.clear();
        }
    }

    pub fn drain_trace(&mut self) -> Vec<TraceEventKind> {
        std::mem::take(&mut self.trace_buffer)
    }

    pub fn trace_enabled(&self) -> bool {
        self.trace_enabled
    }

    pub fn has_pending_absence_confirmation(&self) -> bool {
        self.slots.iter().any(|slot| slot.absent_streak > 0)
    }

    pub fn step_with_frame(
        &mut self,
        event: EngineEvent,
        frame: Option<&Frame>,
        now: Instant,
    ) -> Vec<EngineEffect> {
        if let Some(frame) = frame {
            for slot in &self.slots {
                if let Some(sig) = region_patch_signature(frame, slot.rect) {
                    self.slot_latest_patches.insert(slot.id, sig);
                }
            }
        }
        let mut effects = Vec::new();
        match event {
            EngineEvent::OcrObserved {
                epoch,
                blocks,
                viewport_w: _,
                viewport_h,
            } => {
                if epoch < self.epoch {
                    return effects;
                }
                if epoch > self.epoch {
                    self.epoch = epoch;
                }
                self.last_viewport_h = viewport_h;
                self.handle_observation(blocks, frame, now, &mut effects);
            }
            EngineEvent::TranslationCompleted {
                fence,
                translation,
                speaker,
            } => {
                self.handle_translation_completed(
                    fence,
                    translation,
                    speaker,
                    frame,
                    now,
                    &mut effects,
                );
            }
            EngineEvent::TranslationFailed { fence, reason: _ } => {
                let retry_at = now + self.config.retry_backoff;
                if let Some(idx) = self.find_pending_index(fence) {
                    let _ = self.slots[idx].content.fail_replace(fence, retry_at);
                }
            }
            EngineEvent::WindowMoved {
                scan_offset,
                mon_w,
                mon_h,
            } => {
                let (dx, dy) = (
                    scan_offset.0 - self.config.scan_offset.0,
                    scan_offset.1 - self.config.scan_offset.1,
                );
                self.config.scan_offset = scan_offset;
                self.config.mon_w = mon_w;
                self.config.mon_h = mon_h;
                if dx != 0 || dy != 0 {
                    for slot in &mut self.slots {
                        if let Some(displayed) = displayed_mut(&mut slot.content) {
                            displayed.placed.pos_x += dx;
                            displayed.placed.pos_y += dy;
                        }
                    }
                }
            }
            EngineEvent::WindowResized {
                scan_offset,
                scan_w,
                scan_h,
                mon_w,
                mon_h,
            } => {
                let old_epoch = self.epoch;
                self.config.scan_offset = scan_offset;
                self.config.scan_w = scan_w;
                self.config.scan_h = scan_h;
                self.config.mon_w = mon_w;
                self.config.mon_h = mon_h;
                self.epoch = Epoch(self.epoch.0.wrapping_add(1));
                self.slots.clear();
                self.last_observed.clear();
                self.last_observed_blocks.clear();
                self.last_classified_blocks.clear();
                self.slot_seen_patches.clear();
                self.slot_latest_patches.clear();
                self.last_absent.clear();
                self.last_viewport_h = scan_h as i32;
                effects.push(EngineEffect::CancelEpoch(old_epoch));
            }
            EngineEvent::OcclusionChanged {
                occluding_rects,
                target_focused,
            } => {
                self.occluding_rects = occluding_rects;
                self.target_focused = target_focused;
            }
            EngineEvent::PausedChanged { paused } => {
                self.paused = paused;
            }
            EngineEvent::CaptureLost => {
                let old_epoch = self.epoch;
                self.epoch = Epoch(self.epoch.0.wrapping_add(1));
                self.slots.clear();
                self.last_observed.clear();
                self.last_observed_blocks.clear();
                self.last_classified_blocks.clear();
                self.slot_seen_patches.clear();
                self.slot_latest_patches.clear();
                self.last_absent.clear();
                effects.push(EngineEffect::CancelEpoch(old_epoch));
            }
            EngineEvent::Tick => {
                self.handle_tick(now, &mut effects);
            }
        }
        self.present_if_changed(&mut effects);
        effects
    }

    pub fn step(&mut self, event: EngineEvent, now: Instant) -> Vec<EngineEffect> {
        self.step_with_frame(event, None, now)
    }

    fn alloc_rev(&mut self) -> ContentRev {
        let rev = ContentRev(self.next_content_rev);
        self.next_content_rev = self.next_content_rev.wrapping_add(1);
        rev
    }

    fn handle_observation(
        &mut self,
        blocks: Vec<ObservedBlock>,
        frame: Option<&Frame>,
        now: Instant,
        effects: &mut Vec<EngineEffect>,
    ) {
        self.last_observed = blocks.clone();
        self.last_observed_blocks = blocks.iter().map(|o| o.block.clone()).collect();
        self.last_classified_blocks = build_classified(&blocks);
        self.last_absent.clear();

        let choice_count = blocks
            .iter()
            .filter(|o| o.role == BlockRole::Choice)
            .count();
        let choice_group = if choice_count >= 2 {
            let existing = self
                .slots
                .iter()
                .filter(|s| {
                    s.role == BlockRole::Choice
                        && s.group_id.is_some()
                        && blocks.iter().any(|o| boxes_overlap(s.rect, o.block.rect(), 24))
                })
                .filter_map(|s| s.group_id)
                .next();
            Some(existing.unwrap_or_else(|| {
                let group = GroupId(self.next_group_id);
                self.next_group_id = self.next_group_id.wrapping_add(1);
                group
            }))
        } else {
            None
        };

        let trace_ocr_index = if self.trace_enabled {
            let epoch = self.epoch.0;
            let idx = self.trace_buffer.len();
            self.trace_buffer.push(TraceEventKind::OcrObserved {
                epoch,
                block_count: blocks.len(),
                relations: Vec::new(),
            });
            Some(idx)
        } else {
            None
        };
        let mut trace_relations = Vec::new();

        let mut seen: HashSet<SlotId> = HashSet::new();
        for obs in &blocks {
            let obs_patch = frame.and_then(|f| region_patch_signature(f, obs.block.rect()));
            let relation = classify_observation(obs, &self.slots);
            if self.trace_enabled {
                let slot_id = match relation {
                    ObservationRelation::Same(id)
                    | ObservationRelation::FragmentOf(id)
                    | ObservationRelation::Extends(id)
                    | ObservationRelation::Replaces(id) => Some(id.0),
                    ObservationRelation::Unrelated => None,
                };
                trace_relations.push(TraceRelationSummary {
                    relation: relation_name(relation).to_string(),
                    slot_id,
                    source_hash: hash_text(&obs.block.combined_text),
                    rect: obs.block.rect(),
                });
            }
            match relation {
                ObservationRelation::Same(id) => {
                    if let Some(idx) = self.slots.iter().position(|s| s.id == id) {
                        let existing_rect = self.slots[idx].rect;
                        let obs_rect = obs.block.rect();
                        let geometry_within = rects_within_deadband(existing_rect, obs_rect);
                        let preserve_larger_rect = self.slots[idx].content.displayed().is_some()
                            && rect_is_shrunken_subset(existing_rect, obs_rect);
                        let keep_existing_rect = geometry_within || preserve_larger_rect;
                        let pending_fence = self.slots[idx].content.pending().map(|p| p.fence);
                        if let Some(fence) = pending_fence {
                            let pending_same = self.slots[idx]
                                .content
                                .pending()
                                .map(|p| {
                                    is_same_source_text(
                                        &p.source.raw_text,
                                        &obs.block.combined_text,
                                        0.85,
                                    )
                                })
                                .unwrap_or(false);
                            if !pending_same
                                && self.slots[idx].content.cancel_replace(fence)
                            {
                                effects.push(EngineEffect::CancelTranslation(fence));
                            }
                        }
                        let old_style = self.slots[idx]
                            .content
                            .displayed()
                            .map(|d| d.style.clone())
                            .or_else(|| self.slots[idx].content.pending().map(|p| p.style.clone()));
                        let effective_style = if preserve_larger_rect {
                            if let Some(f) = frame {
                                sample_presentation_style(f, existing_rect, obs.role)
                            } else {
                                let mut s = obs.style.clone();
                                if s.mask_mode == MaskMode::InkPatch && s.bg_patch.is_none() {
                                    if let Some(old) = old_style.as_ref() {
                                        s.bg_patch = old.bg_patch.clone();
                                    }
                                }
                                s
                            }
                        } else {
                            obs.style.clone()
                        };
                        let effective_patch = if keep_existing_rect {
                            self.slot_latest_patches
                                .get(&id)
                                .cloned()
                                .or_else(|| {
                                    frame.and_then(|f| region_patch_signature(f, existing_rect))
                                })
                                .or_else(|| obs_patch.clone())
                        } else {
                            obs_patch.clone()
                        };
                        let slot = &mut self.slots[idx];
                        if !keep_existing_rect {
                            slot.rect = obs_rect;
                            update_source_rect(&mut slot.content, obs_rect);
                        }
                        if slot.role != BlockRole::Speaker {
                            slot.role = obs.role;
                        }
                        slot.last_seen_at = now;
                        slot.absent_streak = 0;
                        if obs.role == BlockRole::Choice {
                            if let Some(group) = choice_group {
                                slot.group_id = Some(group);
                            }
                        } else {
                            slot.group_id = None;
                        }
                        let style_changed = old_style
                            .as_ref()
                            .map(|old| !styles_within_deadband(old, &effective_style))
                            .unwrap_or(true);
                        if style_changed {
                            let _ = slot.content.update_style(effective_style);
                        }
                        if let Some(sig) = effective_patch {
                            if !keep_existing_rect {
                                self.slot_latest_patches.insert(id, sig.clone());
                            }
                            update_source_patch(&mut slot.content, sig.clone());
                            self.slot_seen_patches.insert(id, sig);
                        }
                        seen.insert(id);
                    }
                }
                ObservationRelation::FragmentOf(id) => {
                    if let Some(idx) = self.slots.iter().position(|s| s.id == id) {
                        let has_choice_context = choice_group.is_some()
                            || self.slots.iter().any(|s| s.role == BlockRole::Choice);
                        if self.should_promote_fragment(idx, obs, has_choice_context) {
                            if obs.role == BlockRole::Choice {
                                if let Some(group) = choice_group {
                                    self.slots[idx].group_id = Some(group);
                                }
                            } else {
                                self.slots[idx].group_id = None;
                            }
                            self.request_translation_for_slot(
                                idx,
                                obs,
                                obs_patch.clone(),
                                now,
                                effects,
                            );
                        } else {
                            let existing_rect = self.slots[idx].rect;
                            let role = self.slots[idx].role;
                            let old_style = self.slots[idx]
                                .content
                                .displayed()
                                .map(|d| d.style.clone());
                            let slot = &mut self.slots[idx];
                            slot.last_seen_at = now;
                            slot.absent_streak = 0;
                            if let Some(f) = frame {
                                if slot.content.displayed().is_some() {
                                    let refreshed = sample_presentation_style(f, existing_rect, role);
                                    let style_changed = old_style
                                        .as_ref()
                                        .map(|old| !styles_within_deadband(old, &refreshed))
                                        .unwrap_or(true);
                                    if style_changed {
                                        let _ = slot.content.update_style(refreshed);
                                    }
                                }
                            }
                        }
                        seen.insert(id);
                    }
                }
                ObservationRelation::Extends(id) | ObservationRelation::Replaces(id) => {
                    if let Some(idx) = self.slots.iter().position(|s| s.id == id) {
                        let slot = &mut self.slots[idx];
                        if obs.role == BlockRole::Choice {
                            if let Some(group) = choice_group {
                                slot.group_id = Some(group);
                            }
                        } else {
                            slot.group_id = None;
                        }
                        self.request_translation_for_slot(
                            idx,
                            obs,
                            obs_patch.clone(),
                            now,
                            effects,
                        );
                        seen.insert(id);
                    }
                }
                ObservationRelation::Unrelated => {
                    let id = SlotId(self.next_slot_id);
                    self.next_slot_id = self.next_slot_id.wrapping_add(1);
                    let group_id = if obs.role == BlockRole::Choice {
                        choice_group
                    } else {
                        None
                    };
                    self.slots.push(SceneSlot {
                        id,
                        group_id,
                        role: obs.role,
                        rect: obs.block.rect(),
                        content: SlotContent::Empty { pending: None },
                        absent_streak: 0,
                        last_seen_at: now,
                    });
                    let idx = self.slots.len() - 1;
                    self.request_translation_for_slot(
                        idx,
                        obs,
                        obs_patch.clone(),
                        now,
                        effects,
                    );
                    seen.insert(id);
                }
            }
        }

        let occluded: Vec<bool> = self
            .slots
            .iter()
            .map(|slot| self.is_slot_occluded(slot.rect))
            .collect();
        let active_groups: HashSet<GroupId> = self
            .slots
            .iter()
            .filter(|slot| seen.contains(&slot.id))
            .filter_map(|slot| slot.group_id)
            .collect();
        let all_blocks_absent = blocks.is_empty();
        let protected: HashSet<SlotId> = self
            .slots
            .iter()
            .filter(|slot| !seen.contains(&slot.id))
            .filter(|slot| slot.role != BlockRole::Choice)
            .filter_map(|slot| {
                let prev = self.slot_seen_patches.get(&slot.id)?;
                let curr = self.slot_latest_patches.get(&slot.id)?;
                let same_or_transform = patch_changed_only_by_luma_transform(prev, curr)
                    || (all_blocks_absent
                        && patch_changed_only_by_inverted_luma_transform(prev, curr))
                    || !has_significant_change(prev, curr, 180, 12, 8);
                same_or_transform.then_some(slot.id)
            })
            .collect();
        let mut evict: HashSet<SlotId> = HashSet::new();
        for (slot, &is_occluded) in self.slots.iter_mut().zip(occluded.iter()) {
            if seen.contains(&slot.id) {
                slot.absent_streak = 0;
                continue;
            }
            if let Some(group) = slot.group_id {
                if active_groups.contains(&group) {
                    slot.absent_streak = 0;
                    continue;
                }
            }
            if is_occluded {
                continue;
            }
            if protected.contains(&slot.id) {
                slot.absent_streak = 0;
                continue;
            }
            let threshold = if slot.group_id.is_some() {
                self.config.choice_absence_threshold.max(1)
            } else {
                self.config.absence_threshold.max(1)
            };
            slot.absent_streak = slot.absent_streak.saturating_add(1);
            if slot.absent_streak >= threshold {
                evict.insert(slot.id);
            } else {
                self.last_absent.insert(slot.id);
            }
        }
        let group_ids: HashSet<GroupId> = self
            .slots
            .iter()
            .filter_map(|s| s.group_id)
            .collect();
        for group in group_ids {
            if active_groups.contains(&group) {
                continue;
            }
            let all_due = self
                .slots
                .iter()
                .zip(occluded.iter())
                .filter(|(s, _)| s.group_id == Some(group))
                .all(|(s, &is_occluded)| !is_occluded && evict.contains(&s.id));
            if all_due {
                for s in self.slots.iter().filter(|s| s.group_id == Some(group)) {
                    evict.insert(s.id);
                }
            } else {
                for s in self.slots.iter().filter(|s| s.group_id == Some(group)) {
                    evict.remove(&s.id);
                }
            }
        }
        if !evict.is_empty() {
            let mut evicted_trace = Vec::new();
            for slot in self.slots.iter().filter(|s| evict.contains(&s.id)) {
                if let Some(pending) = slot.content.pending() {
                    effects.push(EngineEffect::CancelTranslation(pending.fence));
                }
                if self.trace_enabled {
                    evicted_trace.push((
                        slot.id.0,
                        slot.group_id.map(|group| group.0),
                        if slot.group_id.is_some() {
                            "group_absent"
                        } else {
                            "absence"
                        },
                    ));
                }
            }
            self.slots.retain(|s| !evict.contains(&s.id));
            self.slot_seen_patches.retain(|id, _| !evict.contains(id));
            self.slot_latest_patches
                .retain(|id, _| !evict.contains(id));
            self.last_absent.retain(|id| !evict.contains(id));
            if self.trace_enabled {
                let epoch = self.epoch.0;
                for (slot_id, group_id, reason) in evicted_trace {
                    self.trace_buffer.push(TraceEventKind::SlotEvicted {
                        epoch,
                        slot_id,
                        group_id,
                        reason: reason.to_string(),
                    });
                }
            }
        }
        if let Some(idx) = trace_ocr_index {
            if let Some(TraceEventKind::OcrObserved { relations, .. }) =
                self.trace_buffer.get_mut(idx)
            {
                *relations = trace_relations;
            }
        }
    }

    fn should_promote_fragment(
        &self,
        idx: usize,
        obs: &ObservedBlock,
        has_choice_context: bool,
    ) -> bool {
        let slot = &self.slots[idx];
        if has_choice_context
            && slot.role != BlockRole::Choice
            && slot.content.displayed().is_some()
            && rect_is_shrunken_subset(slot.rect, obs.block.rect())
        {
            return false;
        }
        let id = slot.id;
        let Some(prev) = self.slot_seen_patches.get(&id) else {
            return false;
        };
        let Some(curr) = self.slot_latest_patches.get(&id) else {
            return false;
        };
        if patch_changed_only_by_luma_transform(prev, curr)
            || patch_changed_only_by_inverted_luma_transform(prev, curr)
        {
            return false;
        }
        has_significant_change(prev, curr, 180, 12, 8)
    }

    fn is_slot_occluded(&self, rect: Rect) -> bool {
        if self.config.occlusion_mode == OcclusionMode::Off || self.occluding_rects.is_empty() {
            return false;
        }
        let (dx, dy) = self.config.scan_offset;
        self.occluding_rects
            .iter()
            .any(|occ| boxes_overlap(rect, occ.translated(-dx, -dy), 0))
    }

    fn request_translation_for_slot(
        &mut self,
        idx: usize,
        obs: &ObservedBlock,
        patch_sig: Option<Vec<u8>>,
        now: Instant,
        effects: &mut Vec<EngineEffect>,
    ) {
        let slot_id = self.slots[idx].id;
        let pending_same = self.slots[idx]
            .content
            .pending()
            .map(|pending| {
                is_same_source_text(&pending.source.raw_text, &obs.block.combined_text, 0.85)
            })
            .unwrap_or(false);
        if pending_same {
            let old_style = self.slots[idx]
                .content
                .displayed()
                .map(|d| d.style.clone())
                .or_else(|| self.slots[idx].content.pending().map(|p| p.style.clone()));
            {
                let slot = &mut self.slots[idx];
                let preserve_larger_rect = slot.content.displayed().is_some()
                    && rect_is_shrunken_subset(slot.rect, obs.block.rect());
                if slot.role != BlockRole::Speaker {
                    slot.role = obs.role;
                }
                if !preserve_larger_rect {
                    slot.rect = obs.block.rect();
                    update_source_rect(&mut slot.content, obs.block.rect());
                }
                slot.absent_streak = 0;
                slot.last_seen_at = now;
                let style_changed = old_style
                    .as_ref()
                    .map(|old| !styles_within_deadband(old, &obs.style))
                    .unwrap_or(true);
                if style_changed {
                    let _ = slot.content.update_style(obs.style.clone());
                }
                if let Some(ref sig) = patch_sig {
                    match &mut slot.content {
                        SlotContent::Empty { pending: Some(p) } => {
                            Arc::make_mut(&mut p.source).patch_sig = Some(sig.clone());
                        }
                        SlotContent::Replacing { incoming, .. } => {
                            Arc::make_mut(&mut incoming.source).patch_sig = Some(sig.clone());
                        }
                        _ => {}
                    }
                    if let Some(displayed) = displayed_mut(&mut slot.content) {
                        Arc::make_mut(&mut displayed.source).patch_sig = Some(sig.clone());
                    }
                }
            }
            if let Some(sig) = patch_sig {
                self.slot_latest_patches.insert(slot_id, sig.clone());
                self.slot_seen_patches.insert(slot_id, sig);
            }
            return;
        }
        let rev = self.alloc_rev();
        let fence = Fence {
            epoch: self.epoch,
            slot_id,
            content_rev: rev,
        };
        let pending = PendingTranslation {
            fence,
            source: Arc::new(source_identity(obs, patch_sig.clone())),
            style: obs.style.clone(),
            requested_at: now,
        };
        let superseded = {
            let slot = &mut self.slots[idx];
            slot.role = obs.role;
            slot.rect = obs.block.rect();
            slot.absent_streak = 0;
            slot.last_seen_at = now;
            slot.content.begin_replace(pending)
        };
        if let Some(sig) = patch_sig {
            self.slot_latest_patches.insert(slot_id, sig.clone());
            self.slot_seen_patches.insert(slot_id, sig);
        }
        if let Some(old_fence) = superseded {
            effects.push(EngineEffect::CancelTranslation(old_fence));
        }
        let group_id = self.slots[idx].group_id;
        let context_blocks = if self.last_observed_blocks.is_empty() {
            vec![obs.block.clone()]
        } else {
            self.last_observed_blocks.clone()
        };
        let classified_blocks = if self.last_classified_blocks.is_empty() {
            build_classified(std::slice::from_ref(obs))
        } else {
            self.last_classified_blocks.clone()
        };
        effects.push(EngineEffect::RequestTranslation(SlotTranslationRequest {
            fence,
            group_id,
            block: obs.block.clone(),
            role: obs.role,
            context_blocks,
            classified_blocks,
            viewport_height: self.last_viewport_h,
        }));
        if self.trace_enabled {
            self.trace_buffer.push(TraceEventKind::TranslationRequested {
                epoch: fence.epoch.0,
                slot_id: slot_id.0,
                content_rev: rev.0,
                source_hash: hash_text(&obs.block.combined_text),
                rect: obs.block.rect(),
            });
        }
    }

    fn find_pending_index(&self, fence: Fence) -> Option<usize> {
        if fence.epoch != self.epoch {
            return None;
        }
        self.slots.iter().position(|s| {
            s.content
                .pending()
                .map(|p| p.fence == fence)
                .unwrap_or(false)
        })
    }

    fn handle_translation_completed(
        &mut self,
        fence: Fence,
        translation: String,
        speaker: Option<String>,
        frame: Option<&Frame>,
        now: Instant,
        effects: &mut Vec<EngineEffect>,
    ) {
        let Some(idx) = self.find_pending_index(fence) else {
            return;
        };
        if self.last_absent.contains(&fence.slot_id) {
            let pending_patch = self.slots[idx]
                .content
                .pending()
                .and_then(|pending| pending.source.patch_sig.clone());
            let latest_patch = self
                .slot_latest_patches
                .get(&fence.slot_id)
                .cloned();
            if patch_vanished(pending_patch.as_deref(), latest_patch.as_deref()) {
                let _ = self.slots[idx].content.drop_pending(fence);
                return;
            }
        }
        let trimmed = translation.trim().to_string();
        if trimmed.is_empty() {
            let retry_at = now + self.config.retry_backoff;
            let _ = self.slots[idx].content.fail_replace(fence, retry_at);
            return;
        }
        if let Some(frame) = frame {
            self.refresh_pending_from_live_frame(idx, fence, frame);
        }
        let pending_source = self.slots[idx]
            .content
            .pending()
            .map(|p| Arc::clone(&p.source));
        let Some(source) = pending_source else {
            return;
        };
        let block = self
            .last_observed
            .iter()
            .find(|o| o.block.combined_text == source.raw_text && boxes_overlap(o.block.rect(), source.rect, 16))
            .map(|o| o.block.clone())
            .unwrap_or_else(|| block_from_source(&source));
        let (pos_x, pos_y, font_size, max_width, est_height) = compute_smart_placement(
            &block,
            &trimmed,
            self.config.mon_w as i32,
            self.config.mon_h as i32,
            self.config.scan_offset,
        );
        let placed = PlacedSlotGeometry {
            pos_x,
            pos_y,
            font_size,
            max_width,
            est_height,
        };
        if self.slots[idx]
            .content
            .finish_replace(fence, trimmed.clone(), placed)
        {
            if self.trace_enabled {
                self.trace_buffer.push(TraceEventKind::TranslationCompleted {
                    epoch: fence.epoch.0,
                    slot_id: fence.slot_id.0,
                    content_rev: fence.content_rev.0,
                    translation_hash: hash_text(&trimmed),
                });
            }
            effects.push(EngineEffect::RecordTurn {
                speaker,
                source: source.raw_text.trim().to_string(),
                translation: trimmed,
            });
        }
    }

    fn refresh_pending_from_live_frame(&mut self, idx: usize, fence: Fence, frame: &Frame) {
        let Some(pending) = self.slots[idx].content.pending() else {
            return;
        };
        if pending.fence != fence {
            return;
        }
        let rect = pending.source.rect;
        let role = pending.source.role;
        let prev_patch = pending.source.patch_sig.clone();
        let Some(curr_patch) = region_patch_signature(frame, rect) else {
            return;
        };
        let changed = match prev_patch.as_deref() {
            Some(prev) => {
                prev != curr_patch.as_slice()
                    && (has_significant_change(prev, &curr_patch, 120, 10, 6)
                        || patch_changed_only_by_luma_transform(prev, &curr_patch)
                        || patch_changed_only_by_inverted_luma_transform(prev, &curr_patch))
            }
            None => true,
        };
        if !changed {
            return;
        }
        let style = sample_presentation_style(frame, rect, role);
        let slot_id = self.slots[idx].id;
        let _ = self.slots[idx].content.update_style(style);
        update_source_patch(&mut self.slots[idx].content, curr_patch.clone());
        self.slot_latest_patches.insert(slot_id, curr_patch.clone());
        self.slot_seen_patches.insert(slot_id, curr_patch);
    }

    fn handle_tick(&mut self, now: Instant, effects: &mut Vec<EngineEffect>) {
        let due: Vec<(usize, Arc<SourceIdentity>)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| match &slot.content {
                SlotContent::Failed { source, retry_at } if now >= *retry_at => {
                    Some((idx, Arc::clone(source)))
                }
                _ => None,
            })
            .collect();
        for (idx, source) in due {
            let role = self.slots[idx].role;
            let obs = self
                .last_observed
                .iter()
                .find(|o| {
                    o.block.combined_text == source.raw_text
                        && boxes_overlap(o.block.rect(), source.rect, 16)
                })
                .cloned()
                .unwrap_or_else(|| ObservedBlock {
                    block: block_from_source(&source),
                    role,
                    style: default_style_for_role(role),
                    speaker: None,
                });
            self.request_translation_for_slot(idx, &obs, source.patch_sig.clone(), now, effects);
        }
    }

    fn present_if_changed(&mut self, effects: &mut Vec<EngineEffect>) {
        let plan = self.build_plan();
        if self.last_plan.as_ref() != Some(&plan) {
            if self.trace_enabled {
                let hidden_for_occlusion = self.config.occlusion_mode == OcclusionMode::Hide
                    && (!self.target_focused || !self.occluding_rects.is_empty());
                self.trace_buffer.push(TraceEventKind::PlanEmitted {
                    epoch: plan.epoch,
                    visible: plan.visible,
                    paused: self.paused,
                    hidden_for_occlusion,
                    occluding_count: plan.occluding_rects.len(),
                    items: item_summaries(&plan.items),
                });
            }
            self.last_plan = Some(plan.clone());
            effects.push(EngineEffect::Present(plan));
        }
    }

    fn build_plan(&self) -> RenderPlan {
        let hide_for_occlusion = self.config.occlusion_mode == OcclusionMode::Hide
            && (!self.target_focused || !self.occluding_rects.is_empty());
        let visible = !self.paused && !hide_for_occlusion;
        let (dx, dy) = self.config.scan_offset;
        let mut items = Vec::new();
        let mut source_obstacles = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            source_obstacles.push(Rect::from_xywh(
                dx + slot.rect.left,
                dy + slot.rect.top,
                slot.rect.width(),
                slot.rect.height(),
            ));
            if let Some(displayed) = slot.content.displayed() {
                if displayed.translation.trim().is_empty() {
                    continue;
                }
                let source = &displayed.source;
                let style = &displayed.style;
                let placed = displayed.placed;
                items.push(OverlayItem {
                    bg_patch: style
                        .bg_patch
                        .as_ref()
                        .map(|patch| Arc::new(patch.translated(dx, dy))),
                    pos_x: placed.pos_x,
                    pos_y: placed.pos_y,
                    font_size: placed.font_size,
                    max_width: placed.max_width,
                    est_height: placed.est_height,
                    actual_w: placed.max_width,
                    trans: displayed.translation.clone(),
                    src_left_mon: dx + source.rect.left,
                    src_w: source.rect.width(),
                    src_top_mon: dy + source.rect.top,
                    src_bottom_mon: dy + source.rect.bottom,
                    bg_rgba: style.bg_rgba,
                    bg_gradient: style.bg_gradient,
                    text_style: style
                        .text_style
                        .map(|style| style.translated(dx, dy)),
                    mask_mode: style.mask_mode,
                    is_speaker: slot.role == BlockRole::Speaker,
                });
            }
        }
        if items.is_empty() {
            source_obstacles.clear();
        }
        let occluding_rects = if self.config.occlusion_mode == OcclusionMode::Off {
            Vec::new()
        } else {
            self.occluding_rects.clone()
        };
        RenderPlan {
            epoch: self.epoch.0,
            visible,
            items,
            source_obstacles,
            scan_offset: self.config.scan_offset,
            occluding_rects,
        }
    }
}

fn relation_name(relation: ObservationRelation) -> &'static str {
    match relation {
        ObservationRelation::Same(_) => "Same",
        ObservationRelation::Extends(_) => "Extends",
        ObservationRelation::FragmentOf(_) => "FragmentOf",
        ObservationRelation::Replaces(_) => "Replaces",
        ObservationRelation::Unrelated => "Unrelated",
    }
}

fn displayed_mut(content: &mut SlotContent) -> Option<&mut Displayed> {
    match content {
        SlotContent::Stable(displayed) => Some(displayed),
        SlotContent::Replacing { displayed, .. } => Some(displayed),
        _ => None,
    }
}

fn update_source_rect(content: &mut SlotContent, rect: Rect) {
    match content {
        SlotContent::Stable(displayed) => {
            Arc::make_mut(&mut displayed.source).rect = rect;
        }
        SlotContent::Replacing {
            displayed,
            incoming,
        } => {
            Arc::make_mut(&mut displayed.source).rect = rect;
            Arc::make_mut(&mut incoming.source).rect = rect;
        }
        SlotContent::Empty {
            pending: Some(pending),
        } => {
            Arc::make_mut(&mut pending.source).rect = rect;
        }
        SlotContent::Failed { source, .. } => {
            Arc::make_mut(source).rect = rect;
        }
        SlotContent::Empty { pending: None } => {}
    }
}

fn source_identity(obs: &ObservedBlock, patch_sig: Option<Vec<u8>>) -> SourceIdentity {
    let raw_text = obs.block.combined_text.clone();
    SourceIdentity {
        normalized_text: normalize_source_text(&raw_text),
        raw_text,
        rect: obs.block.rect(),
        role: obs.role,
        patch_sig,
    }
}

fn update_source_patch(content: &mut SlotContent, sig: Vec<u8>) {
    match content {
        SlotContent::Stable(displayed) => {
            Arc::make_mut(&mut displayed.source).patch_sig = Some(sig);
        }
        SlotContent::Replacing {
            displayed,
            incoming,
        } => {
            Arc::make_mut(&mut displayed.source).patch_sig = Some(sig.clone());
            Arc::make_mut(&mut incoming.source).patch_sig = Some(sig);
        }
        SlotContent::Empty {
            pending: Some(pending),
        } => {
            Arc::make_mut(&mut pending.source).patch_sig = Some(sig);
        }
        SlotContent::Failed { source, .. } => {
            Arc::make_mut(source).patch_sig = Some(sig);
        }
        SlotContent::Empty { pending: None } => {}
    }
}

fn patch_vanished(prev: Option<&[u8]>, curr: Option<&[u8]>) -> bool {
    let (Some(prev), Some(curr)) = (prev, curr) else {
        return false;
    };
    if prev == curr {
        return false;
    }
    if patch_changed_only_by_luma_transform(prev, curr)
        || patch_changed_only_by_inverted_luma_transform(prev, curr)
    {
        return false;
    }
    has_significant_change(prev, curr, 180, 12, 8)
}

fn sample_presentation_style(frame: &Frame, rect: Rect, role: BlockRole) -> PresentationStyle {
    let mask_mode = MaskMode::from_role(role.as_str());
    let sampled = sample_text_block_style(frame, rect);
    let bg_patch = if mask_mode == MaskMode::InkPatch {
        sample_background_patch(frame, rect).map(Arc::new)
    } else {
        None
    };
    PresentationStyle {
        bg_patch,
        bg_rgba: sampled.as_ref().map(|s| s.bg_rgba),
        bg_gradient: sampled.as_ref().and_then(|s| s.bg_gradient),
        text_style: sampled,
        mask_mode,
    }
}

fn rect_is_shrunken_subset(existing: Rect, candidate: Rect) -> bool {
    let contained = candidate.left >= existing.left - 12
        && candidate.top >= existing.top - 12
        && candidate.right <= existing.right + 12
        && candidate.bottom <= existing.bottom + 12;
    let shrunk = candidate.height() < existing.height() - 4
        || candidate.width() < existing.width() - 8;
    contained && shrunk
}

fn rects_within_deadband(a: Rect, b: Rect) -> bool {
    (a.left - b.left).abs() <= 4
        && (a.top - b.top).abs() <= 4
        && (a.right - b.right).abs() <= 4
        && (a.bottom - b.bottom).abs() <= 4
}

fn color_within(a: [u8; 3], b: [u8; 3], tolerance: u8) -> bool {
    a[0].abs_diff(b[0]) <= tolerance
        && a[1].abs_diff(b[1]) <= tolerance
        && a[2].abs_diff(b[2]) <= tolerance
}

fn rgba_within(a: [u8; 4], b: [u8; 4], tolerance: u8) -> bool {
    color_within([a[0], a[1], a[2]], [b[0], b[1], b[2]], tolerance)
        && a[3].abs_diff(b[3]) <= tolerance
}

fn option_color_within(
    a: Option<[u8; 3]>,
    b: Option<[u8; 3]>,
    tolerance: u8,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => color_within(a, b, tolerance),
        _ => false,
    }
}

fn option_rgba_within(a: Option<[u8; 4]>, b: Option<[u8; 4]>, tolerance: u8) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => rgba_within(a, b, tolerance),
        _ => false,
    }
}

fn gradient_within(a: &BackgroundGradient, b: &BackgroundGradient, tolerance: u8) -> bool {
    color_within(a.top_left, b.top_left, tolerance)
        && color_within(a.top_right, b.top_right, tolerance)
        && color_within(a.bottom_left, b.bottom_left, tolerance)
        && color_within(a.bottom_right, b.bottom_right, tolerance)
}

fn option_gradient_within(
    a: Option<BackgroundGradient>,
    b: Option<BackgroundGradient>,
    tolerance: u8,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => gradient_within(&a, &b, tolerance),
        _ => false,
    }
}

fn option_rect_within(a: Option<Rect>, b: Option<Rect>, tolerance: i32) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            (a.left - b.left).abs() <= tolerance
                && (a.top - b.top).abs() <= tolerance
                && (a.right - b.right).abs() <= tolerance
                && (a.bottom - b.bottom).abs() <= tolerance
        }
        _ => false,
    }
}

fn text_style_within_deadband(a: &TextBlockStyle, b: &TextBlockStyle) -> bool {
    rgba_within(a.bg_rgba, b.bg_rgba, 8)
        && option_gradient_within(a.bg_gradient, b.bg_gradient, 8)
        && option_color_within(a.fg_rgb, b.fg_rgb, 8)
        && option_rgba_within(a.outline_rgba, b.outline_rgba, 8)
        && option_rect_within(a.surface_rect, b.surface_rect, 4)
        && option_rect_within(a.ink_rect, b.ink_rect, 4)
        && a.centered_in_surface == b.centered_in_surface
        && a.busy_background == b.busy_background
}

fn bg_patches_match(a: &Option<Arc<BackgroundPatch>>, b: &Option<Arc<BackgroundPatch>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            Arc::ptr_eq(a, b)
                || (a.left == b.left
                    && a.top == b.top
                    && a.width == b.width
                    && a.height == b.height
                    && a.mask == b.mask
                    && a.rgb == b.rgb)
        }
        _ => false,
    }
}

fn styles_within_deadband(a: &PresentationStyle, b: &PresentationStyle) -> bool {
    a.mask_mode == b.mask_mode
        && bg_patches_match(&a.bg_patch, &b.bg_patch)
        && option_rgba_within(a.bg_rgba, b.bg_rgba, 8)
        && option_gradient_within(a.bg_gradient, b.bg_gradient, 8)
        && match (&a.text_style, &b.text_style) {
            (None, None) => true,
            (Some(a), Some(b)) => text_style_within_deadband(a, b),
            _ => false,
        }
}

fn block_from_source(source: &SourceIdentity) -> DialogueBlock {
    DialogueBlock {
        lines: Vec::new(),
        left: source.rect.left,
        top: source.rect.top,
        right: source.rect.right,
        bottom: source.rect.bottom,
        combined_text: source.raw_text.clone(),
        avg_line_height: source.rect.height().max(12),
    }
}

fn default_style_for_role(role: BlockRole) -> PresentationStyle {
    PresentationStyle {
        bg_rgba: Some([14, 15, 22, 238]),
        mask_mode: MaskMode::from_role(role.as_str()),
        ..Default::default()
    }
}

fn build_classified(blocks: &[ObservedBlock]) -> Vec<ClassifiedBlock> {
    let frame_speaker = blocks
        .iter()
        .find(|o| o.role == BlockRole::Speaker)
        .map(|o| o.block.combined_text.trim().to_string())
        .filter(|s| !s.is_empty());
    blocks
        .iter()
        .map(|o| ClassifiedBlock {
            block: o.block.clone(),
            role: o.role,
            speaker: if o.role == BlockRole::Dialogue {
                o.speaker
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| frame_speaker.clone())
            } else {
                None
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OcrLine;

    fn config() -> EngineConfig {
        EngineConfig {
            source_lang: "ja".to_string(),
            target_lang: "en".to_string(),
            occlusion_mode: OcclusionMode::Clip,
            absence_threshold: 2,
            choice_absence_threshold: 2,
            retry_backoff: Duration::from_millis(750),
            scan_offset: (10, 20),
            scan_w: 800,
            scan_h: 600,
            mon_w: 1920,
            mon_h: 1080,
        }
    }

    fn block(text: &str, left: i32, top: i32, w: i32, h: i32) -> DialogueBlock {
        DialogueBlock {
            lines: vec![OcrLine {
                text: text.to_string(),
                left,
                top,
                width: w,
                height: h,
                conf: 95.0,
            }],
            left,
            top,
            right: left + w,
            bottom: top + h,
            combined_text: text.to_string(),
            avg_line_height: h,
        }
    }

    fn style(tag: u8) -> PresentationStyle {
        PresentationStyle {
            bg_patch: None,
            bg_rgba: Some([tag, tag, tag, 238]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
        }
    }

    fn observed(text: &str, rect: (i32, i32, i32, i32), role: BlockRole) -> ObservedBlock {
        ObservedBlock {
            block: block(text, rect.0, rect.1, rect.2, rect.3),
            role,
            style: style(10),
            speaker: None,
        }
    }

    fn ocr_event(engine: &SceneEngine, blocks: Vec<ObservedBlock>) -> EngineEvent {
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks,
            viewport_w: 800,
            viewport_h: 600,
        }
    }

    fn requests(effects: &[EngineEffect]) -> Vec<&SlotTranslationRequest> {
        effects
            .iter()
            .filter_map(|e| match e {
                EngineEffect::RequestTranslation(req) => Some(req),
                _ => None,
            })
            .collect()
    }

    fn presents(effects: &[EngineEffect]) -> Vec<&RenderPlan> {
        effects
            .iter()
            .filter_map(|e| match e {
                EngineEffect::Present(plan) => Some(plan),
                _ => None,
            })
            .collect()
    }

    fn dispatch_new_slot(
        engine: &mut SceneEngine,
        text: &str,
        rect: (i32, i32, i32, i32),
        now: Instant,
    ) -> Fence {
        let effects = engine.step(
            ocr_event(engine, vec![observed(text, rect, BlockRole::Dialogue)]),
            now,
        );
        let reqs = requests(&effects);
        assert_eq!(reqs.len(), 1);
        reqs[0].fence
    }

    fn complete(
        engine: &mut SceneEngine,
        fence: Fence,
        translation: &str,
        now: Instant,
    ) -> Vec<EngineEffect> {
        engine.step(
            EngineEvent::TranslationCompleted {
                fence,
                translation: translation.to_string(),
                speaker: None,
            },
            now,
        )
    }

    #[test]
    fn replace_keeps_displayed_until_new_translation_arrives() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence_a = dispatch_new_slot(&mut engine, "古い台詞です", (100, 400, 400, 80), now);
        complete(&mut engine, fence_a, "Old line", now);

        let effects = engine.step(
            ocr_event(
                &engine,
                vec![observed(
                    "完全に新しい台詞",
                    (100, 400, 400, 80),
                    BlockRole::Dialogue,
                )],
            ),
            now,
        );
        let reqs = requests(&effects);
        assert_eq!(reqs.len(), 1);
        let fence_b = reqs[0].fence;
        assert_ne!(fence_a, fence_b);
        let present = presents(&effects);
        assert!(present.is_empty());
        assert_eq!(engine.slots()[0].content.displayed().unwrap().translation, "Old line");

        let cancels: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                EngineEffect::CancelTranslation(f) => Some(*f),
                _ => None,
            })
            .collect();
        assert!(cancels.is_empty());

        let effects = complete(&mut engine, fence_b, "New line", now);
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert_eq!(present[0].items.len(), 1);
        assert_eq!(present[0].items[0].trans, "New line");

        let stale = complete(&mut engine, fence_a, "Stale", now);
        assert!(presents(&stale).is_empty());
    }

    #[test]
    fn replacing_same_slot_cancels_only_that_slots_fence() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence_a = dispatch_new_slot(&mut engine, "一つ目の台詞", (100, 100, 300, 60), now);
        let fence_b = dispatch_new_slot(&mut engine, "二つ目の台詞", (100, 300, 300, 60), now);
        assert_ne!(fence_a.slot_id, fence_b.slot_id);

        let effects = engine.step(
            ocr_event(
                &engine,
                vec![
                    observed("別の台詞に変わる", (100, 100, 300, 60), BlockRole::Dialogue),
                    observed("二つ目の台詞", (100, 300, 300, 60), BlockRole::Dialogue),
                ],
            ),
            now,
        );
        let cancels: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                EngineEffect::CancelTranslation(f) => Some(*f),
                _ => None,
            })
            .collect();
        assert_eq!(cancels, vec![fence_a]);
        let reqs = requests(&effects);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].fence.slot_id, fence_a.slot_id);
        assert!(engine
            .slots()
            .iter()
            .any(|s| s.content.pending().map(|p| p.fence) == Some(fence_b)));
    }

    #[test]
    fn fragment_observation_never_replaces_or_spawns() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(
            &mut engine,
            "これはとても長い台詞です",
            (100, 400, 500, 80),
            now,
        );
        complete(&mut engine, fence, "This is a long line", now);
        let effects = engine.step(
            ocr_event(
                &engine,
                vec![observed(
                    "これはとても",
                    (100, 400, 180, 80),
                    BlockRole::Dialogue,
                )],
            ),
            now,
        );
        assert!(requests(&effects).is_empty());
        assert!(engine.slots().len() == 1);
        let slot = &engine.slots()[0];
        assert!(matches!(slot.content, SlotContent::Stable(_)));
        assert_eq!(
            slot.content.displayed().unwrap().translation,
            "This is a long line"
        );
    }

    #[test]
    fn same_observation_updates_style_without_retranslating() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(&mut engine, "同じ台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence, "Same line", now);

        let mut obs = observed("同じ台詞です", (100, 400, 300, 60), BlockRole::Dialogue);
        obs.style = style(200);
        let effects = engine.step(ocr_event(&engine, vec![obs]), now);
        assert!(requests(&effects).is_empty());
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert_eq!(present[0].items[0].bg_rgba, Some([200, 200, 200, 238]));
        assert_eq!(present[0].items[0].trans, "Same line");
    }

    #[test]
    fn choice_group_groups_and_evicts_atomically() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let effects = engine.step(
            ocr_event(
                &engine,
                vec![
                    observed("選択肢一", (100, 400, 200, 40), BlockRole::Choice),
                    observed("選択肢二", (100, 460, 200, 40), BlockRole::Choice),
                ],
            ),
            now,
        );
        let reqs = requests(&effects);
        assert_eq!(reqs.len(), 2);
        let g1 = reqs[0].group_id;
        let g2 = reqs[1].group_id;
        assert!(g1.is_some());
        assert_eq!(g1, g2);
        complete(&mut engine, reqs[0].fence, "Choice one", now);
        complete(&mut engine, reqs[1].fence, "Choice two", now);
        assert_eq!(engine.slots().len(), 2);

        let effects = engine.step(ocr_event(&engine, vec![]), now);
        assert_eq!(engine.slots().len(), 2);
        assert!(presents(&effects).is_empty());

        let effects = engine.step(ocr_event(&engine, vec![]), now);
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert!(present[0].items.is_empty());
        assert!(engine.slots().is_empty());
    }

    #[test]
    fn absence_skips_occluded_slots() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(&mut engine, "隠れた台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence, "Hidden line", now);

        let occlusion = Rect::from_xywh(110, 420, 200, 100);
        engine.step(
            EngineEvent::OcclusionChanged {
                occluding_rects: vec![occlusion],
                target_focused: true,
            },
            now,
        );
        for _ in 0..5 {
            engine.step(ocr_event(&engine, vec![]), now);
        }
        assert_eq!(engine.slots().len(), 1);
        assert!(engine.slots()[0].absent_streak == 0);

        engine.step(
            EngineEvent::OcclusionChanged {
                occluding_rects: vec![],
                target_focused: true,
            },
            now,
        );
        engine.step(ocr_event(&engine, vec![]), now);
        assert_eq!(engine.slots().len(), 1);
        engine.step(ocr_event(&engine, vec![]), now);
        assert!(engine.slots().is_empty());
    }

    #[test]
    fn window_moved_repositions_in_one_plan_without_requests() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(&mut engine, "動く台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence, "Moved line", now);
        let before_pos = engine.slots()[0].content.displayed().unwrap().placed.pos_x;

        let effects = engine.step(
            EngineEvent::WindowMoved {
                scan_offset: (40, 50),
                mon_w: 1920,
                mon_h: 1080,
            },
            now,
        );
        assert!(requests(&effects).is_empty());
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert_eq!(present[0].scan_offset, (40, 50));
        assert_eq!(present[0].items.len(), 1);
        assert_eq!(present[0].items[0].src_left_mon, 40 + 100);
        assert_eq!(
            present[0].items[0].pos_x,
            before_pos + 30
        );
    }

    #[test]
    fn window_resized_bumps_epoch_cancels_and_clears() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(&mut engine, "台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence, "Line", now);
        let old_epoch = engine.epoch();

        let effects = engine.step(
            EngineEvent::WindowResized {
                scan_offset: (0, 0),
                scan_w: 1024,
                scan_h: 768,
                mon_w: 1920,
                mon_h: 1080,
            },
            now,
        );
        assert_eq!(engine.epoch().0, old_epoch.0 + 1);
        assert!(engine.slots().is_empty());
        let cancels: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                EngineEffect::CancelEpoch(e) => Some(*e),
                _ => None,
            })
            .collect();
        assert_eq!(cancels, vec![old_epoch]);
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert_eq!(present[0].epoch, engine.epoch().0);
        assert!(present[0].items.is_empty());
    }

    #[test]
    fn pause_and_hide_occlusion_fold_into_plan_visible() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence = dispatch_new_slot(&mut engine, "表示台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence, "Visible line", now);

        let effects = engine.step(EngineEvent::PausedChanged { paused: true }, now);
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert!(!present[0].visible);
        let effects = engine.step(EngineEvent::PausedChanged { paused: true }, now);
        assert!(presents(&effects).is_empty());
        let effects = engine.step(EngineEvent::PausedChanged { paused: false }, now);
        assert!(presents(&effects)[0].visible);

        let mut hide_config = config();
        hide_config.occlusion_mode = OcclusionMode::Hide;
        let mut hide_engine = SceneEngine::new(hide_config);
        let fence = dispatch_new_slot(&mut hide_engine, "隠す台詞です", (100, 400, 300, 60), now);
        complete(&mut hide_engine, fence, "Hide line", now);
        let effects = hide_engine.step(
            EngineEvent::OcclusionChanged {
                occluding_rects: vec![Rect::from_xywh(0, 0, 50, 50)],
                target_focused: true,
            },
            now,
        );
        let present = presents(&effects);
        assert_eq!(present.len(), 1);
        assert!(!present[0].visible);
        let effects = hide_engine.step(
            EngineEvent::OcclusionChanged {
                occluding_rects: vec![],
                target_focused: false,
            },
            now,
        );
        assert!(!presents(&effects)[0].visible);
        let effects = hide_engine.step(
            EngineEvent::OcclusionChanged {
                occluding_rects: vec![],
                target_focused: true,
            },
            now,
        );
        assert!(presents(&effects)[0].visible);
    }

    #[test]
    fn tick_deduplicates_present_and_retries_after_backoff() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        assert!(engine.step(EngineEvent::Tick, now).is_empty());
        let fence = dispatch_new_slot(&mut engine, "失敗する台詞", (100, 400, 300, 60), now);
        let effects = engine.step(
            EngineEvent::TranslationFailed {
                fence,
                reason: "timeout".to_string(),
            },
            now,
        );
        assert!(requests(&effects).is_empty());
        let early = engine.step(EngineEvent::Tick, now + Duration::from_millis(100));
        assert!(requests(&early).is_empty());
        let due = engine.step(EngineEvent::Tick, now + Duration::from_millis(800));
        let reqs = requests(&due);
        assert_eq!(reqs.len(), 1);
        assert_ne!(reqs[0].fence, fence);
        let again = engine.step(EngineEvent::Tick, now + Duration::from_millis(801));
        assert!(requests(&again).is_empty());
    }

    #[test]
    fn failed_replacement_keeps_displayed_content() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let fence_a = dispatch_new_slot(&mut engine, "元の台詞です", (100, 400, 300, 60), now);
        complete(&mut engine, fence_a, "Original", now);
        let effects = engine.step(
            ocr_event(
                &engine,
                vec![observed(
                    "置き換えの台詞",
                    (100, 400, 300, 60),
                    BlockRole::Dialogue,
                )],
            ),
            now,
        );
        let fence_b = requests(&effects)[0].fence;
        let effects = engine.step(
            EngineEvent::TranslationFailed {
                fence: fence_b,
                reason: "network".to_string(),
            },
            now,
        );
        let present = presents(&effects);
        assert!(present.is_empty());
        assert_eq!(engine.slots()[0].content.displayed().unwrap().translation, "Original");
    }

    #[test]
    fn build_classified_never_attaches_npc_speaker_to_choices_or_prompts() {
        let blocks = vec![
            observed("真田明彦", (150, 740, 100, 26), BlockRole::Speaker),
            observed("よし、じゃあ行くか。", (320, 780, 320, 36), BlockRole::Dialogue),
            observed("考えさせて", (680, 420, 180, 36), BlockRole::Choice),
            observed("TALK", (150, 770, 80, 20), BlockRole::Prompt),
        ];
        let classified = build_classified(&blocks);
        assert_eq!(classified[0].speaker, None);
        assert_eq!(classified[1].speaker.as_deref(), Some("真田明彦"));
        assert_eq!(
            classified[2].speaker, None,
            "choice block must never inherit NPC speaker tag"
        );
        assert_eq!(
            classified[3].speaker, None,
            "prompt block must never inherit NPC speaker tag"
        );
    }

    #[test]
    fn build_classified_preserves_per_block_speakers_for_multi_speaker_dialogue() {
        let mut first = observed("おはよう、陽介。", (320, 780, 320, 36), BlockRole::Dialogue);
        first.speaker = Some("天城雪子".to_string());
        let mut second = observed("おう、雪子か。", (320, 840, 320, 36), BlockRole::Dialogue);
        second.speaker = Some("花村陽介".to_string());
        let mut prompt = observed("どうする？", (120, 420, 220, 36), BlockRole::Prompt);
        prompt.speaker = Some("天城雪子".to_string());
        let blocks = vec![
            observed("真田明彦", (150, 740, 100, 26), BlockRole::Speaker),
            first,
            second,
            prompt,
        ];
        let classified = build_classified(&blocks);
        assert_eq!(classified[0].speaker, None);
        assert_eq!(classified[1].speaker.as_deref(), Some("天城雪子"));
        assert_eq!(classified[2].speaker.as_deref(), Some("花村陽介"));
        assert_eq!(classified[3].speaker, None);
    }

    #[test]
    fn same_observation_does_not_downgrade_existing_speaker_slot_role() {
        let now = Instant::now();
        let mut engine = SceneEngine::new(config());
        let effects = engine.step(
            ocr_event(
                &engine,
                vec![observed("真田明彦", (158, 740, 86, 24), BlockRole::Speaker)],
            ),
            now,
        );
        let fence = requests(&effects)[0].fence;
        complete(&mut engine, fence, "Akihiko Sanada", now);
        assert_eq!(engine.slots()[0].role, BlockRole::Speaker);

        engine.step(
            ocr_event(
                &engine,
                vec![observed("真田明彦", (158, 740, 86, 24), BlockRole::Dialogue)],
            ),
            now + Duration::from_millis(200),
        );
        assert_eq!(
            engine.slots()[0].role,
            BlockRole::Speaker,
            "same observation on a speaker nameplate must not downgrade slot.role to Dialogue"
        );
    }
}
