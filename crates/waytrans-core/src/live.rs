use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::warn;

use crate::appearance::SELF_CAPTURE_UNDERLAY_ALPHA;
use crate::context::{ContextPack, ContextStore, Role, TurnRecord, DEFAULT_CONTEXT_BUDGET_CHARS};
use crate::diff::{
    border_ring_luma_drift, border_ring_matches, border_ring_polarity_delta,
    border_ring_signature, compute_image_signature, has_significant_change,
    patch_changed_only_by_inverted_luma_transform, patch_changed_only_by_luma_transform,
    region_patch_signature, sample_background_patch, sample_text_block_style,
    underlay_cell_coverage, underlay_signature, underlay_signature_changed_masked,
};
use crate::layout::compute_smart_placement;
use crate::ocr::read_blocks_from_frame;
use crate::settle::{has_change_outside_rects, PixelSettleGate, SettleDecision, StaticHudFilter};
use crate::text_pipe::{dialogue_to_anchored_blocks, TextPipeEvent, TextPipeNormalizer};
use crate::tracking::{
    is_ocr_fragment_of_source, is_same_source_text, rect_geometry_changed, same_row_superset,
    FrameEvidence, StableReadTracker, StickyEvidence, StickySubtitle, SubtitleReconciler,
    SurfacePalette, SurfacePolarity, SurfaceSample,
};
use crate::translator::TranslatorService;
use crate::types::{
    boxes_overlap, significant_overlap, BackgroundPatch, DialogueBlock, Frame,
    MaskMode, OcrEngine, OverlayItem, OverlayRenderer, PlacedOverlayBlock, Rect,
    Result as CoreResult, ScreenCapture, TextBlockStyle,
};
use crate::vn_layout::{
    classify_block_roles, BlockRole, ClassifiedBlock, VnLayoutProfile, VnLayoutTracker,
};

fn try_swap_sticky_palette<F>(
    sticky: &mut [StickySubtitle],
    indices: &[usize],
    mut sample_border: F,
) -> bool
where
    F: FnMut(&StickySubtitle) -> Option<Vec<u8>>,
{
    let mut matched_samples: Vec<(usize, SurfaceSample)> = Vec::new();
    for &idx in indices {
        let Some(sub) = sticky.get(idx) else {
            return false;
        };
        let Some(live_border) = sample_border(sub) else {
            return false;
        };
        let Some(cached) = sub.surface_palette.match_live(&live_border) else {
            return false;
        };
        matched_samples.push((idx, cached.clone()));
    }
    if matched_samples.is_empty() {
        return false;
    }
    for (idx, sample) in matched_samples {
        if let Some(sub) = sticky.get_mut(idx) {
            sub.apply_surface_sample(sample);
        }
    }
    true
}

fn build_frame_evidence(
    sticky: &[StickySubtitle],
    frame: &Frame,
    guard: Option<&SelfCaptureGuard>,
    inplace_covered: bool,
    selective_dirty_rects: Option<&[Rect]>,
    surface_only_rects: &[Rect],
) -> FrameEvidence {
    let items = sticky
        .iter()
        .map(|s| {
            let surface_only_change = surface_only_rects.iter().any(|&r| r == s.src_rect);
            if inplace_covered {
                StickyEvidence {
                    inplace_unchanged: guard
                        .map(|g| g.border_unchanged(frame, s))
                        .unwrap_or(false),
                    source_unchanged: None,
                    source_luma_only: false,
                    surface_only_change,
                    refreshed_patch_sig: None,
                }
            } else if let Some(dirty_rects) = selective_dirty_rects {
                let is_dirty = dirty_rects.iter().any(|&r| r == s.src_rect);
                let (src_ok, source_luma_only) = if is_dirty {
                    source_patch_status(frame, s)
                } else {
                    (true, false)
                };
                let refreshed_patch_sig = if is_dirty || surface_only_change {
                    region_patch_signature(frame, s.src_rect)
                } else {
                    s.src_patch_sig.clone()
                };
                StickyEvidence {
                    inplace_unchanged: !is_dirty,
                    source_unchanged: Some(src_ok),
                    source_luma_only,
                    surface_only_change,
                    refreshed_patch_sig,
                }
            } else {
                let (src_ok, source_luma_only) = source_patch_status(frame, s);
                let refreshed_patch_sig = region_patch_signature(frame, s.src_rect);
                StickyEvidence {
                    inplace_unchanged: false,
                    source_unchanged: Some(src_ok),
                    source_luma_only,
                    surface_only_change,
                    refreshed_patch_sig,
                }
            }
        })
        .collect();
    FrameEvidence { sticky: items }
}

fn refresh_subtitle_surface_from_clean_frame(
    sub: &mut StickySubtitle,
    frame: &Frame,
    curr_border: Vec<u8>,
) {
    if let Some(sig) = region_patch_signature(frame, sub.src_rect) {
        sub.src_patch_sig = Some(sig);
    }
    sub.bg_patch = if sub.mask_mode == MaskMode::InkPatch {
        sample_background_patch(frame, sub.src_rect).map(Arc::new)
    } else {
        None
    };
    if let Some(sampled_style) = sample_text_block_style(frame, sub.src_rect) {
        sub.bg_rgba = Some(sampled_style.bg_rgba);
        sub.bg_gradient = sampled_style.bg_gradient;
        sub.text_style = Some(sampled_style);
    }
    sub.surface_palette.insert(SurfaceSample {
        polarity: SurfacePolarity::from_bg_rgba(sub.bg_rgba),
        border_sig: curr_border.clone(),
        bg_patch: sub.bg_patch.clone(),
        bg_rgba: sub.bg_rgba,
        bg_gradient: sub.bg_gradient,
        text_style: sub.text_style,
    });
    sub.border_sig = Some(curr_border);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivePhase {
    Paused,
    Idle,
    Stabilizing,
    Translating { scene_gen: u64 },
    Displaying,
}

#[derive(Debug, Clone)]
pub struct LiveLoopState {
    pub phase: LivePhase,
    pub scene_gen: u64,
        pub last_img_sig: Option<Vec<u8>>,
    pub last_text_hash: String,
    pub pending_scan: bool,
    pub needs_followup_scan: bool,
    pub next_retry_at: Option<Instant>,
    pub in_flight_key: Option<(u64, String)>,
}

impl LiveLoopState {
    pub fn new() -> Self {
        Self {
            phase: LivePhase::Idle,
            scene_gen: 0,
                        last_img_sig: None,
            last_text_hash: String::new(),
            pending_scan: false,
            needs_followup_scan: false,
            next_retry_at: None,
            in_flight_key: None,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.phase == LivePhase::Paused
    }

    pub fn pause(&mut self) -> bool {
        if self.phase == LivePhase::Paused {
            return false;
        }
        self.phase = LivePhase::Paused;
        self.scene_gen = self.scene_gen.wrapping_add(1);
        self.in_flight_key = None;
        true
    }

    pub fn resume(&mut self) -> bool {
        if self.phase != LivePhase::Paused {
            return false;
        }
        self.phase = LivePhase::Idle;
        self.last_img_sig = None;
        self.last_text_hash.clear();
        self.in_flight_key = None;
        true
    }


    pub fn must_scan(&self, now: Instant) -> bool {
        self.pending_scan
            || self.needs_followup_scan
            || self.next_retry_at.map(|t| now >= t).unwrap_or(false)
    }

    pub fn on_scene_cleared(&mut self) {
        self.scene_gen = self.scene_gen.wrapping_add(1);
        self.in_flight_key = None;
        if self.phase != LivePhase::Paused {
            self.phase = if self.pending_scan {
                LivePhase::Stabilizing
            } else {
                LivePhase::Idle
            };
        }
    }

    pub fn begin_translation(&mut self, request_sig: String) -> Option<u64> {
        if let Some((_, ref active_sig)) = self.in_flight_key {
            if active_sig == &request_sig {
                return None;
            }
        }
        self.scene_gen = self.scene_gen.wrapping_add(1);
        let gen = self.scene_gen;
        self.in_flight_key = Some((gen, request_sig));
        if self.phase != LivePhase::Paused {
            self.phase = LivePhase::Translating { scene_gen: gen };
        }
        Some(gen)
    }

    pub fn accept_translation(
        &mut self,
        response_gen: u64,
        any_failed: bool,
        has_subtitles: bool,
        now: Instant,
    ) -> bool {
        if response_gen != self.scene_gen {
            return false;
        }
        self.in_flight_key = None;
        if any_failed {
            self.next_retry_at = Some(now + Duration::from_millis(750));
            self.needs_followup_scan = true;
        } else {
            self.next_retry_at = None;
        }
        if self.phase != LivePhase::Paused {
            self.phase = if has_subtitles {
                LivePhase::Displaying
            } else if self.pending_scan {
                LivePhase::Stabilizing
            } else {
                LivePhase::Idle
            };
        }
        true
    }

    pub fn update_after_reconcile(
        &mut self,
        pending_scan: bool,
        needs_followup_scan: bool,
        has_subtitles: bool,
    ) {
        self.pending_scan = pending_scan;
        self.needs_followup_scan = needs_followup_scan;
        if self.phase == LivePhase::Paused {
            return;
        }
        if let Some((gen, _)) = self.in_flight_key {
            self.phase = LivePhase::Translating { scene_gen: gen };
        } else if pending_scan {
            self.phase = LivePhase::Stabilizing;
        } else if has_subtitles {
            self.phase = LivePhase::Displaying;
        } else {
            self.phase = LivePhase::Idle;
        }
    }

    pub fn next_poll_delay(&self, base_interval: Duration) -> Duration {
        let fast = matches!(self.phase, LivePhase::Translating { .. })
            || self.pending_scan
            || self.needs_followup_scan;
        if fast {
            base_interval.min(Duration::from_millis(8))
        } else if self.phase == LivePhase::Displaying  {
            base_interval.min(Duration::from_millis(16))
        } else {
            base_interval
        }
    }
}

enum PeekOutcome {
    None,
    PaletteSwapped,
    FullRevealed,
    SelectiveRevealed {
        clean_masks: Vec<Rect>,
        dirty_rects: Vec<Rect>,
    },
}

impl PeekOutcome {
    fn has_revealed_frame(&self) -> bool {
        matches!(
            self,
            PeekOutcome::FullRevealed | PeekOutcome::SelectiveRevealed { .. }
        )
    }

    fn is_full_reveal(&self) -> bool {
        matches!(self, PeekOutcome::FullRevealed)
    }

    fn is_selective_reveal(&self) -> bool {
        matches!(self, PeekOutcome::SelectiveRevealed { .. })
    }

    fn is_palette_swapped(&self) -> bool {
        matches!(self, PeekOutcome::PaletteSwapped)
    }
}

#[derive(Debug, Clone)]
pub struct SelfCaptureGuard {
    active_mask_rects: Vec<Rect>,
    next_inplace_peek_at: Instant,
    inplace_peek_backoff_secs: f64,
    last_intrusion_sig: String,
    settle_delay: Duration,
    pending_border_peek: bool,
    pending_eviction_peek: bool,
    consecutive_reveal_timeouts: u32,
}

impl SelfCaptureGuard {
    pub fn new(now: Instant) -> Self {
        Self {
            active_mask_rects: Vec::new(),
            next_inplace_peek_at: now,
            inplace_peek_backoff_secs: 0.0,
            last_intrusion_sig: String::new(),
            settle_delay: Duration::from_millis(32),
            pending_border_peek: false,
            pending_eviction_peek: false,
            consecutive_reveal_timeouts: 0,
        }
    }

    pub fn active_masks(&self) -> &[Rect] {
        &self.active_mask_rects
    }

    pub fn clear(&mut self) {
        self.active_mask_rects.clear();
        self.last_intrusion_sig.clear();
        self.pending_border_peek = false;
        self.pending_eviction_peek = false;
        self.consecutive_reveal_timeouts = 0;
    }

    pub fn should_peek_inplace(
        &self,
        has_subtitles: bool,
        now: Instant,
    ) -> bool {
        has_subtitles && now >= self.next_inplace_peek_at
    }

    pub fn should_peek_for_underlay(&self, now: Instant) -> bool {
        self.inplace_peek_backoff_secs == 0.0 || now >= self.next_inplace_peek_at
    }

    pub fn mark_border_changed(&mut self) {
        self.pending_border_peek = true;
    }

    pub fn mark_eviction_peek(&mut self) {
        self.pending_eviction_peek = true;
    }

    pub fn is_eviction_peek_due(
        &self,
        has_subtitles: bool,
        now: Instant,
    ) -> bool {
        self.pending_eviction_peek && has_subtitles && now >= self.next_inplace_peek_at
    }

    pub fn is_deferred_peek_due(
        &self,
        has_subtitles: bool,
        now: Instant,
    ) -> bool {
        (self.pending_border_peek || self.pending_eviction_peek)
            && has_subtitles
            && now >= self.next_inplace_peek_at
    }

    pub fn ocr_masks(
        &self,
        sticky: &[StickySubtitle],
        hid_for_inplace: bool,
    ) -> Vec<Rect> {
        if hid_for_inplace {
            return Vec::new();
        }
        let mut out = self.active_mask_rects.clone();
        if !out.is_empty() {
            for s in sticky {
                let tight = s
                    .text_style
                    .and_then(|st| st.ink_rect)
                    .unwrap_or(s.src_rect);
                out.push(tight);
            }
        }
        out
    }

    pub fn underlay_changed_one(&self, frame: &Frame, sub: &StickySubtitle) -> bool {
        let Some(ref prev) = sub.underlay_sig else {
            return false;
        };
        let Some(curr) = underlay_signature(frame, sub.src_rect) else {
            return false;
        };
        let covered = underlay_cell_coverage(sub.src_rect, sub.bg_patch.as_deref());
        underlay_signature_changed_masked(prev, &curr, &covered)
    }

    pub fn underlay_changed(&self, frame: &Frame, sticky: &[StickySubtitle]) -> bool {
        sticky.iter().any(|sub| self.underlay_changed_one(frame, sub))
    }

    fn effective_border_rect(&self, src_rect: Rect) -> Rect {
        let mut out = src_rect;
        for &m in &self.active_mask_rects {
            if boxes_overlap(src_rect, m, 8) {
                out.left = out.left.min(m.left);
                out.top = out.top.min(m.top);
                out.right = out.right.max(m.right);
                out.bottom = out.bottom.max(m.bottom);
            }
        }
        out
    }

    fn right_tail_rect(&self, src_rect: Rect, frame_w: i32) -> Option<Rect> {
        let eff = self.effective_border_rect(src_rect);
        let left = eff.right + 2;
        let right = (left + 160).min(frame_w);
        if right - left < 16 || src_rect.height() < 8 {
            return None;
        }
        Some(Rect {
            left,
            top: src_rect.top,
            right,
            bottom: src_rect.bottom,
        })
    }

    pub fn right_tail_changed_one(&self, frame: &Frame, sub: &StickySubtitle) -> bool {
        let Some(ref prev) = sub.right_tail_sig else {
            return false;
        };
        let Some(tail_rect) = self.right_tail_rect(sub.src_rect, frame.width as i32) else {
            return false;
        };
        if self
            .active_mask_rects
            .iter()
            .any(|&m| !boxes_overlap(sub.src_rect, m, 8) && boxes_overlap(tail_rect, m, 0))
        {
            return false;
        }
        let Some(curr) = region_patch_signature(frame, tail_rect) else {
            return false;
        };
        has_significant_change(prev, &curr, 320, 18, 8)
    }

    pub fn right_tail_changed(&self, frame: &Frame, sticky: &[StickySubtitle]) -> bool {
        sticky
            .iter()
            .any(|sub| self.right_tail_changed_one(frame, sub))
    }

    pub fn border_unchanged(&self, frame: &Frame, sub: &StickySubtitle) -> bool {
        let Some(ref prev_sig) = sub.border_sig else {
            return false;
        };
        let border_rect = self.effective_border_rect(sub.src_rect);
        let Some(curr_sig) =
            border_ring_signature(frame, border_rect, 20, &self.active_mask_rects)
        else {
            return false;
        };
        border_ring_matches(prev_sig, &curr_sig)
    }

    pub fn border_polarity_delta(&self, frame: &Frame, sub: &StickySubtitle) -> i8 {
        let Some(ref prev_sig) = sub.border_sig else {
            return 0;
        };
        let border_rect = self.effective_border_rect(sub.src_rect);
        let Some(curr_sig) =
            border_ring_signature(frame, border_rect, 20, &self.active_mask_rects)
        else {
            return 0;
        };
        border_ring_polarity_delta(prev_sig, &curr_sig)
    }

    pub fn dirty_subtitle_indices(&self, frame: &Frame, sticky: &[StickySubtitle]) -> Vec<usize> {
        sticky
            .iter()
            .enumerate()
            .filter_map(|(idx, sub)| {
                if self.underlay_changed_one(frame, sub)
                    || !self.border_unchanged(frame, sub)
                    || self.right_tail_changed_one(frame, sub)
                {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn border_sig_for_block(
        &self,
        frame: &Frame,
        rect: Rect,
    ) -> Option<Vec<u8>> {
        border_ring_signature(frame, rect, 20, &[])
    }

    pub fn should_peek_for_intrusion(
        &mut self,
        sticky: &[StickySubtitle],
        raw_blocks: &[DialogueBlock],
        _now: Instant,
    ) -> bool {
        let sig = intrusion_signature(sticky, raw_blocks, &self.active_mask_rects);
        if sig.is_empty() || sig == self.last_intrusion_sig {
            return false;
        }
        self.last_intrusion_sig = sig;
        true
    }

    fn wait_for_revealed_frame(
        &mut self,
        capture: &mut dyn ScreenCapture,
        pre_sigs: &[(&StickySubtitle, Vec<u8>)],
    ) -> Option<Frame> {
        let mut last_candidate: Option<Frame> = None;
        for _ in 0..4 {
            let Ok(candidate) = capture.capture_fresh(Duration::from_millis(25)) else {
                continue;
            };
            let all_revealed = pre_sigs.is_empty()
                || pre_sigs.iter().all(|(s, pre_sig)| {
                    region_patch_signature(&candidate, s.src_rect)
                        .map(|curr| has_significant_change(pre_sig, &curr, 120, 8, 3))
                        .unwrap_or(false)
                });
            if all_revealed {
                self.consecutive_reveal_timeouts = 0;
                return Some(candidate);
            }
            last_candidate = Some(candidate);
        }
        self.consecutive_reveal_timeouts = self.consecutive_reveal_timeouts.saturating_add(1);
        if self.consecutive_reveal_timeouts >= 2 {
            self.consecutive_reveal_timeouts = 0;
            return last_candidate.or_else(|| capture.capture().ok());
        }
        None
    }

    pub fn capture_unmasked_inplace_frame(
        &mut self,
        capture: &mut dyn ScreenCapture,
        overlay: &mut dyn OverlayRenderer,
        sticky: &[StickySubtitle],
    ) -> (Option<Frame>, bool) {
        if sticky.is_empty() {
            return (capture.capture().ok(), false);
        }
        let Ok(frame_before) = capture.capture() else {
            return (None, false);
        };
        let pre_sigs: Vec<(&StickySubtitle, Vec<u8>)> = sticky
            .iter()
            .filter(|s| s.mask_mode != MaskMode::Ignore)
            .filter_map(|s| region_patch_signature(&frame_before, s.src_rect).map(|sig| (s, sig)))
            .collect();

        let _ = overlay.set_visible(false);
        let clean = self.wait_for_revealed_frame(capture, &pre_sigs);
        (clean, true)
    }

    pub fn capture_selective_unmasked_frame(
        &mut self,
        capture: &mut dyn ScreenCapture,
        overlay: &mut dyn OverlayRenderer,
        sticky: &[StickySubtitle],
        dirty_indices: &[usize],
        scan_offset: (i32, i32),
    ) -> (Option<Frame>, Vec<Rect>) {
        if dirty_indices.is_empty() {
            return (capture.capture().ok(), Vec::new());
        }
        let Ok(frame_before) = capture.capture() else {
            return (None, Vec::new());
        };
        let pre_sigs: Vec<(&StickySubtitle, Vec<u8>)> = dirty_indices
            .iter()
            .filter_map(|&idx| {
                let s = sticky.get(idx)?;
                if s.mask_mode == MaskMode::Ignore {
                    return None;
                }
                region_patch_signature(&frame_before, s.src_rect).map(|sig| (s, sig))
            })
            .collect();

        let mut clean_items: Vec<OverlayItem> = sticky
            .iter()
            .enumerate()
            .filter(|(idx, _)| !dirty_indices.contains(idx))
            .map(|(_, s)| build_overlay_item(s, scan_offset, true))
            .collect();
        let clean_obstacles: Vec<Rect> = sticky
            .iter()
            .enumerate()
            .filter(|(idx, _)| !dirty_indices.contains(idx))
            .map(|(_, s)| {
                Rect::from_xywh(
                    scan_offset.0 + s.src_rect.left,
                    scan_offset.1 + s.src_rect.top,
                    s.src_rect.width(),
                    s.src_rect.height(),
                )
            })
            .collect();

        let clean_masks = overlay
            .update_subtitles(&mut clean_items, &clean_obstacles, scan_offset)
            .unwrap_or_default();
        let clean = self.wait_for_revealed_frame(capture, &pre_sigs);
        (clean, clean_masks)
    }

    pub fn record_render_committed(
        &mut self,
        has_subtitles: bool,
        revealed_full: bool,
        content_changed: bool,
        now: Instant,
    ) {
        if revealed_full || !has_subtitles {
            self.pending_border_peek = false;
        }
        self.consecutive_reveal_timeouts = 0;
        if !has_subtitles {
            self.pending_eviction_peek = false;
            self.inplace_peek_backoff_secs = 0.0;
            self.last_intrusion_sig.clear();
            self.next_inplace_peek_at = now;
            return;
        }
        let cooldown = now + Duration::from_millis(500);
        if content_changed {
            self.inplace_peek_backoff_secs = 0.0;
            self.last_intrusion_sig.clear();
            self.next_inplace_peek_at = cooldown;
        } else {
            // Same-content redraw (style/geometry refresh): do not reset the
            // peek backoff or forget intrusion state, or static dialogue with
            // jittery OCR/offset will blink forever at the cooldown cadence.
            self.next_inplace_peek_at = self.next_inplace_peek_at.max(cooldown);
        }
    }

    pub fn record_peek_backoff(&mut self, now: Instant) {
        self.pending_border_peek = false;
        self.pending_eviction_peek = false;
        self.inplace_peek_backoff_secs = (self.inplace_peek_backoff_secs * 2.0).max(1.5).min(6.0);
        self.next_inplace_peek_at = now + Duration::from_secs_f64(self.inplace_peek_backoff_secs);
    }

    pub fn update_masks(&mut self, new_masks: Vec<Rect>, prev_mask_count: usize) -> bool {
        self.active_mask_rects = new_masks;
        self.active_mask_rects.len() < prev_mask_count
    }

    pub fn settle_after_render(
        &mut self,
        capture: &mut dyn ScreenCapture,
        sticky: &mut [StickySubtitle],
        unmasked_frame: Option<&Frame>,
        check_all: bool,
        now: Instant,
    ) -> (Option<Vec<u8>>, bool) {
        let clean_sigs: Vec<(usize, Vec<u8>)> = unmasked_frame
            .map(|clean| {
                sticky
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| {
                        s.miss_count == 0
                            && s.mask_mode != MaskMode::Ignore
                            && (check_all || s.underlay_sig.is_none())
                    })
                    .filter_map(|(idx, s)| {
                        region_patch_signature(clean, s.src_rect).map(|sig| (idx, sig))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut post_frame = None;
        let mut last_candidate = None;
        for _ in 0..4 {
            let Ok(candidate) = capture.capture_fresh(self.settle_delay) else {
                continue;
            };
            let all_clean = clean_sigs.iter().all(|(idx, clean_sig)| {
                sticky
                    .get(*idx)
                    .and_then(|s| region_patch_signature(&candidate, s.src_rect))
                    .map(|curr| has_significant_change(clean_sig, &curr, 120, 8, 3))
                    .unwrap_or(false)
            });
            if all_clean {
                post_frame = Some(candidate);
                break;
            }
            last_candidate = Some(candidate);
        }
        let Some(post_frame) = post_frame.or(last_candidate) else {
            return (None, false);
        };
        let sig = compute_image_signature(&post_frame, &self.active_mask_rects);
        let mut flipped_during_render = false;
        for (idx, s) in sticky.iter_mut().enumerate() {
                if s.miss_count > 0 {
                    continue;
                }
                let border_rect = self.effective_border_rect(s.src_rect);
                let post_border =
                    border_ring_signature(&post_frame, border_rect, 20, &self.active_mask_rects);
                let compare_border = if s.underlay_sig.is_some() {
                    post_border.as_ref()
                } else {
                    None
                };
                if let (Some(ref prev_border), Some(curr_border)) = (&s.border_sig, compare_border) {
                    if border_ring_polarity_delta(prev_border, curr_border) != 0 {
                        flipped_during_render = true;
                        continue;
                    }
                } else if let Some(ref prev_border) = s.border_sig {
                    if let Some(same_rect_post) = border_ring_signature(
                        &post_frame,
                        s.src_rect,
                        20,
                        &self.active_mask_rects,
                    ) {
                        if border_ring_polarity_delta(prev_border, &same_rect_post) != 0 {
                            flipped_during_render = true;
                            continue;
                        }
                    }
                }
                if let Some(ref bsig) = post_border {
                    s.surface_palette.record(
                        bsig.clone(),
                        s.bg_patch.clone(),
                        s.bg_rgba,
                        s.bg_gradient,
                        s.text_style,
                    );
                }
                s.border_sig = post_border;
                s.underlay_sig = match clean_sigs.iter().find(|(clean_idx, _)| *clean_idx == idx)
                {
                    Some((_, clean_sig)) => region_patch_signature(&post_frame, s.src_rect)
                        .filter(|curr| {
                            has_significant_change(clean_sig, curr, 120, 8, 3)
                        })
                        .and_then(|_| underlay_signature(&post_frame, s.src_rect)),
                    None => underlay_signature(&post_frame, s.src_rect),
                };
                s.right_tail_sig = self
                    .right_tail_rect(s.src_rect, post_frame.width as i32)
                    .and_then(|r| region_patch_signature(&post_frame, r));
        }
        if flipped_during_render {
            self.pending_border_peek = true;
            self.next_inplace_peek_at = now;
            return (None, true);
        }
        (Some(sig), false)
    }
}

fn normalize_intrusion_text(text: &str) -> String {
    let stripped: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    stripped
        .trim_matches(|c: char| "…・.。、".contains(c))
        .to_string()
}

fn same_dialogue_row(a: Rect, b: Rect) -> bool {
    let vert_overlap = a.bottom.min(b.bottom) - a.top.max(b.top);
    if vert_overlap <= 0 {
        return false;
    }
    let min_h = a.height().min(b.height()).max(1);
    vert_overlap * 100 >= min_h * 50
}

fn is_sticky_text_fragment(rb: &DialogueBlock, s: &StickySubtitle) -> bool {
    if is_ocr_fragment_of_source(&s.source_text, &rb.combined_text, rb.rect(), s.src_rect) {
        return true;
    }
    let frag = normalize_intrusion_text(&rb.combined_text);
    let src = normalize_intrusion_text(&s.source_text);
    if frag.is_empty() || src.is_empty() {
        return false;
    }
    let similar =
        src.contains(&frag) || is_same_source_text(&s.source_text, &rb.combined_text, 0.75);
    if !similar {
        return false;
    }
    let rb_rect = rb.rect();
    let near_row = same_dialogue_row(rb_rect, s.src_rect);
    let near_box = rb_rect.right >= s.src_rect.left - 48 && rb_rect.left <= s.src_rect.right + 48;
    near_row && (near_box || frag.chars().count() >= 2)
}

fn intrusion_signature(
    sticky: &[StickySubtitle],
    raw_blocks: &[DialogueBlock],
    active_masks: &[Rect],
) -> String {
    if sticky.is_empty() || raw_blocks.is_empty() {
        return String::new();
    }
    let mut hits = Vec::new();
    for rb in raw_blocks {
        let rb_rect = rb.rect();
        if sticky
            .iter()
            .any(|other| significant_overlap(rb_rect, other.src_rect, 0.3))
        {
            continue;
        }
        if sticky
            .iter()
            .any(|other| is_sticky_text_fragment(rb, other))
        {
            continue;
        }
        for s in sticky {
            let mut eff_right = s.src_rect.right;
            let mut eff_left = s.src_rect.left;
            for &m in active_masks {
                if boxes_overlap(s.src_rect, m, 8) {
                    eff_left = eff_left.min(m.left);
                    eff_right = eff_right.max(m.right);
                }
            }
            let horiz_reach = (s.src_rect.height() * 4).clamp(120, 260);
            if same_dialogue_row(rb_rect, s.src_rect)
                && rb.left <= eff_right + horiz_reach
                && rb.right >= eff_left - 48
            {
                let norm = normalize_intrusion_text(&rb.combined_text);
                if !norm.is_empty() {
                    hits.push(norm);
                }
                break;
            }
        }
    }
    hits.sort();
    hits.dedup();
    hits.join("|")
}

fn source_patch_status(frame: &Frame, sub: &StickySubtitle) -> (bool, bool) {
    let Some(ref prev_sig) = sub.src_patch_sig else {
        return (false, false);
    };
    let Some(curr_sig) = region_patch_signature(frame, sub.src_rect) else {
        return (false, false);
    };
    if !has_significant_change(prev_sig, &curr_sig, 200, 12, 6) {
        return (true, false);
    }
    if patch_changed_only_by_luma_transform(prev_sig, &curr_sig) {
        return (true, true);
    }
    (false, false)
}

fn resolve_classified_blocks(
    context_blocks: &[DialogueBlock],
    classified_hint: &[ClassifiedBlock],
    viewport_height: i32,
) -> Vec<ClassifiedBlock> {
    if !classified_hint.is_empty() {
        let mut matched = Vec::with_capacity(context_blocks.len());
        let mut all_matched = true;
        for cb in context_blocks {
            let found = classified_hint
                .iter()
                .find(|h| {
                    h.block.combined_text == cb.combined_text
                        && h.block.top == cb.top
                        && h.block.left == cb.left
                })
                .or_else(|| {
                    classified_hint
                        .iter()
                        .find(|h| significant_overlap(h.block.rect(), cb.rect(), 0.5))
                });
            if let Some(h) = found {
                matched.push(ClassifiedBlock {
                    block: cb.clone(),
                    role: h.role,
                    speaker: h.speaker.clone(),
                });
            } else {
                all_matched = false;
                break;
            }
        }
        if all_matched {
            return matched;
        }
    }
    classify_block_roles(context_blocks, viewport_height)
}

fn present_speakers_from_classified(classified: &[ClassifiedBlock]) -> Vec<String> {
    let mut speakers = Vec::new();
    for cb in classified {
        let candidate = if cb.role == BlockRole::Speaker {
            Some(cb.block.combined_text.trim())
        } else {
            cb.speaker.as_deref().map(str::trim)
        };
        if let Some(sp) = candidate {
            if !sp.is_empty() && !speakers.iter().any(|existing| existing == sp) {
                speakers.push(sp.to_string());
            }
        }
    }
    speakers
}

fn record_turns_in_context_store(
    context_store: &mut ContextStore,
    scene_gen: u64,
    context_blocks: &[DialogueBlock],
    classified: Option<&[ClassifiedBlock]>,
    translations: &[String],
    viewport_height: i32,
) {
    let fallback;
    let resolved = match classified {
        Some(cb) if cb.len() == context_blocks.len() => cb,
        _ => {
            fallback = classify_block_roles(context_blocks, viewport_height);
            &fallback
        }
    };
    let records: Vec<TurnRecord> = resolved
        .iter()
        .zip(translations.iter())
        .filter(|(cb, tr)| !cb.block.combined_text.trim().is_empty() && !tr.trim().is_empty())
        .map(|(cb, tr)| TurnRecord {
            scene_gen,
            speaker: cb.speaker.clone().filter(|s| !s.trim().is_empty()),
            role: Role::from_role_str(cb.role.as_str()),
            source: cb.block.combined_text.trim().to_string(),
            translation: tr.trim().to_string(),
        })
        .collect();
    context_store.observe(records);
}

fn sticky_content_signature(sticky: &[StickySubtitle]) -> String {
    sticky
        .iter()
        .map(|s| format!("{}:{}", s.source_text, s.trans))
        .collect::<Vec<_>>()
        .join("|")
}

fn build_overlay_item(
    s: &StickySubtitle,
    scan_offset: (i32, i32),
    underlay_self_capture: bool,
) -> OverlayItem {
    OverlayItem::from_placed_block(
        PlacedOverlayBlock {
            bg_patch: s.bg_patch.clone(),
            pos_x: s.pos_x,
            pos_y: s.pos_y,
            font_size: s.font_size,
            max_width: s.max_width,
            est_height: s.est_height,
            trans: &s.trans,
            src_rect: s.src_rect,
            bg_rgba: s.bg_rgba.map(|mut c| {
                c[3] = if underlay_self_capture {
                    SELF_CAPTURE_UNDERLAY_ALPHA
                } else {
                    255
                };
                c
            }),
            bg_gradient: s.bg_gradient,
            text_style: s.text_style,
            mask_mode: s.mask_mode,
        },
        scan_offset,
    )
}

#[derive(Debug, Clone)]
pub struct LiveSessionConfig {
    pub source_lang: String,
    pub target_lang: String,
    pub psm: i32,
    pub base_interval: Duration,
    pub min_confidence: f32,
    pub min_line_confidence: f32,
    pub pixel_settle_frames: u32,
    pub enable_static_hud_filter: bool,
    pub enable_vn_archetype_layout: bool,
    pub occlusion_mode: crate::types::OcclusionMode,
}

impl LiveSessionConfig {
    pub fn new(
        source_lang: impl Into<String>,
        target_lang: impl Into<String>,
        psm: i32,
        base_interval: Duration,
    ) -> Self {
        Self {
            source_lang: source_lang.into(),
            target_lang: target_lang.into(),
            psm,
            base_interval,
            min_confidence: 30.0,
            min_line_confidence: 62.0,
            pixel_settle_frames: 0,
            enable_static_hud_filter: true,
            enable_vn_archetype_layout: false,
            occlusion_mode: crate::types::OcclusionMode::Clip,
        }
    }

    pub fn with_smart_vn_pipeline(mut self, settle_frames: u32) -> Self {
        self.pixel_settle_frames = settle_frames;
        self.enable_static_hud_filter = true;
        self.enable_vn_archetype_layout = true;
        self
    }

    pub fn with_occlusion_mode(mut self, mode: crate::types::OcclusionMode) -> Self {
        self.occlusion_mode = mode;
        self
    }
}

pub struct LiveSession<C, O, R> {
    capture: C,
    ocr: O,
    overlay: R,
    worker: TranslationWorker,
    translator: Option<Arc<TranslatorService>>,
    config: LiveSessionConfig,
    scan_w: u32,
    scan_h: u32,
    mon_w: u32,
    mon_h: u32,
    scan_offset: (i32, i32),
    state: LiveLoopState,
    self_capture_guard: Option<SelfCaptureGuard>,
    settle_gate: PixelSettleGate,
    hud_filter: StaticHudFilter,
    vn_layout: VnLayoutTracker,
    tracker: StableReadTracker,
    reconciler: SubtitleReconciler,
    sticky_subtitles: Vec<StickySubtitle>,
    context_store: ContextStore,
    layout_profile_key: Option<String>,
    last_occluding_rects: Vec<Rect>,
    hidden_for_occlusion: bool,
    last_classified_blocks: Vec<ClassifiedBlock>,
    last_raw_blocks: Vec<DialogueBlock>,
}

impl<C, O, R> LiveSession<C, O, R>
where
    C: ScreenCapture,
    O: OcrEngine,
    R: OverlayRenderer,
{
    pub fn new(
        capture: C,
        ocr: O,
        overlay: R,
        translator: Arc<TranslatorService>,
        config: LiveSessionConfig,
        now: Instant,
    ) -> Self {
        let worker = TranslationWorker::spawn(Arc::clone(&translator));
        Self::with_worker(capture, ocr, overlay, worker, Some(translator), config, now)
    }

    pub fn with_worker(
        capture: C,
        ocr: O,
        overlay: R,
        worker: TranslationWorker,
        translator: Option<Arc<TranslatorService>>,
        config: LiveSessionConfig,
        now: Instant,
    ) -> Self {
        let (scan_x, scan_y, scan_w, scan_h) = capture.scan_geometry();
        let (mon_x, mon_y, mon_w, mon_h) = capture.monitor_geometry();
        let scan_offset = (scan_x - mon_x, scan_y - mon_y);
        let self_capture_guard = capture
            .captures_own_overlay()
            .then(|| SelfCaptureGuard::new(now));
        let state = LiveLoopState::new();
        let use_pixel_settle = self_capture_guard.is_none() && config.pixel_settle_frames > 0;
        let settle_gate = PixelSettleGate::new(config.pixel_settle_frames.max(1), 12, 6, 24);
        let tracker_required = if use_pixel_settle { 1 } else { 2 };

        let profile = translator
            .as_ref()
            .and_then(|t| t.profile.clone())
            .unwrap_or_default();
        let layout_profile_key = (!profile.is_empty()).then(|| profile.clone());
        let vn_layout = layout_profile_key
            .as_deref()
            .and_then(|key| VnLayoutProfile::load_from_path(&VnLayoutProfile::default_path(key)).ok())
            .map(|p| VnLayoutTracker::from_profile(p, 12))
            .unwrap_or_default();

        Self {
            capture,
            ocr,
            overlay,
            worker,
            translator,
            config,
            scan_w,
            scan_h,
            mon_w,
            mon_h,
            scan_offset,
            state,
            self_capture_guard,
            settle_gate,
            hud_filter: StaticHudFilter::default(),
            vn_layout,
            tracker: StableReadTracker::new(tracker_required, 0.85),
            reconciler: SubtitleReconciler::new(2),
            sticky_subtitles: Vec::new(),
            context_store: ContextStore::for_profile(profile),
            layout_profile_key,
            last_occluding_rects: Vec::new(),
            hidden_for_occlusion: false,
            last_classified_blocks: Vec::new(),
            last_raw_blocks: Vec::new(),
        }
    }

    pub fn state(&self) -> &LiveLoopState {
        &self.state
    }

    pub fn context_store(&self) -> &ContextStore {
        &self.context_store
    }

    pub fn has_self_capture_guard(&self) -> bool {
        self.self_capture_guard.is_some()
    }

    pub fn set_paused(&mut self, paused: bool) -> bool {
        if paused {
            if self.state.pause() {
                self.worker.cancel_below(self.state.scene_gen);
                let _ = self.overlay.set_visible(false);
                return true;
            }
        } else if self.state.resume() {
            self.settle_gate.reset();
            let _ = self.overlay.set_visible(true);
            return true;
        }
        false
    }


    fn read_and_process_blocks(
        &mut self,
        frame: &Frame,
        ocr_masks: &[Rect],
    ) -> CoreResult<Vec<DialogueBlock>> {
        let raw = read_blocks_from_frame(
            &self.ocr,
            frame,
            &self.config.source_lang,
            self.config.psm,
            ocr_masks,
            self.config.min_confidence,
            self.config.min_line_confidence,
        )?;
        Ok(self.apply_scene_pipeline(raw, frame.width as i32, frame.height as i32))
    }

    fn apply_scene_pipeline(
        &mut self,
        raw_blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
    ) -> Vec<DialogueBlock> {
        let mut blocks = raw_blocks;
        if self.config.enable_static_hud_filter {
            blocks = self.hud_filter.filter_scene(
                blocks,
                self.mon_w as i32,
                self.mon_h as i32,
                self.scan_offset,
            );
        }
        let frame_occluded = self.is_layout_occluded(&blocks, viewport_w, viewport_h);
        let classified = if self.config.enable_vn_archetype_layout {
            let arch = self.vn_layout.classify_with_occlusion(
                blocks,
                viewport_w,
                viewport_h,
                frame_occluded,
            );
            if self.vn_layout.profile_dirty() {
                if let Some(ref key) = self.layout_profile_key {
                    let _ = self
                        .vn_layout
                        .to_profile(key)
                        .save_to_path(&VnLayoutProfile::default_path(key));
                }
                self.vn_layout.clear_profile_dirty();
            }
            arch.into_classified_blocks()
        } else {
            classify_block_roles(&blocks, viewport_h)
        };
        let out = classified.iter().map(|cb| cb.block.clone()).collect();
        self.last_classified_blocks = classified;
        out
    }

    fn restore_full_overlay(&mut self) {
        let underlay_self_capture = self.self_capture_guard.is_some();
        let mut restore_items: Vec<OverlayItem> = self
            .sticky_subtitles
            .iter()
            .map(|s| build_overlay_item(s, self.scan_offset, underlay_self_capture))
            .collect();
        let _ = self
            .overlay
            .update_subtitles(&mut restore_items, &[], self.scan_offset);
    }

    fn sync_capture_geometry(&mut self) -> (bool, bool) {
        let (scan_x, scan_y, scan_w, scan_h) = self.capture.scan_geometry();
        let (mon_x, mon_y, mon_w, mon_h) = self.capture.monitor_geometry();
        let new_offset = (scan_x - mon_x, scan_y - mon_y);
        if new_offset == self.scan_offset
            && scan_w == self.scan_w
            && scan_h == self.scan_h
            && mon_w == self.mon_w
            && mon_h == self.mon_h
        {
            return (false, false);
        }

        let resized = scan_w != self.scan_w
            || scan_h != self.scan_h
            || mon_w != self.mon_w
            || mon_h != self.mon_h;
        let dx = new_offset.0 - self.scan_offset.0;
        let dy = new_offset.1 - self.scan_offset.1;

        self.scan_w = scan_w;
        self.scan_h = scan_h;
        self.mon_w = mon_w;
        self.mon_h = mon_h;
        self.scan_offset = new_offset;

        if resized {
            self.sticky_subtitles.clear();
            self.last_classified_blocks.clear();
            self.last_raw_blocks.clear();
            self.tracker.reset();
            self.reconciler.reset();
            self.settle_gate.reset();
            self.hud_filter.reset();
            self.vn_layout.reset();
            self.state.on_scene_cleared();
            self.worker.cancel_below(self.state.scene_gen);
            self.state.last_img_sig = None;
            self.state.last_text_hash.clear();
            self.state.pending_scan = true;
            if let Some(ref mut guard) = self.self_capture_guard {
                guard.clear();
            }
            let _ = self.overlay.update_subtitles(&mut [], &[], self.scan_offset);
            (false, true)
        } else {
            for sub in &mut self.sticky_subtitles {
                sub.pos_x += dx;
                sub.pos_y += dy;
            }
            self.state.last_text_hash.clear();
            (!self.sticky_subtitles.is_empty(), false)
        }
    }

    fn is_layout_occluded(
        &self,
        blocks: &[DialogueBlock],
        viewport_w: i32,
        viewport_h: i32,
    ) -> bool {
        if self.config.occlusion_mode == crate::types::OcclusionMode::Off
            || self.last_occluding_rects.is_empty()
        {
            return false;
        }
        let scan_occ: Vec<Rect> = self
            .last_occluding_rects
            .iter()
            .map(|r| r.translated(-self.scan_offset.0, -self.scan_offset.1))
            .collect();
        if let Some(slot) = self.vn_layout.dialogue_slot() {
            let slot_rect = slot.rect.to_pixels(viewport_w, viewport_h);
            if scan_occ.iter().any(|&occ| boxes_overlap(slot_rect, occ, 0)) {
                return true;
            }
        }
        if let Some(slot) = self.vn_layout.speaker_slot() {
            let slot_rect = slot.rect.to_pixels(viewport_w, viewport_h);
            if scan_occ.iter().any(|&occ| boxes_overlap(slot_rect, occ, 0)) {
                return true;
            }
        }
        blocks
            .iter()
            .any(|b| scan_occ.iter().any(|&occ| boxes_overlap(b.rect(), occ, 0)))
    }

    fn sync_occlusion(&mut self) {
        match self.config.occlusion_mode {
            crate::types::OcclusionMode::Off => {
                if !self.last_occluding_rects.is_empty() {
                    self.last_occluding_rects.clear();
                    let _ = self.overlay.set_occluding_rects(&[]);
                }
                if self.hidden_for_occlusion {
                    self.hidden_for_occlusion = false;
                    let _ = self.overlay.set_visible(true);
                }
            }
            crate::types::OcclusionMode::Clip => {
                let rects = self.capture.occluding_rects();
                if rects != self.last_occluding_rects {
                    self.last_occluding_rects = rects;
                    let _ = self.overlay.set_occluding_rects(&self.last_occluding_rects);
                }
                if self.hidden_for_occlusion {
                    self.hidden_for_occlusion = false;
                    let _ = self.overlay.set_visible(true);
                }
            }
            crate::types::OcclusionMode::Hide => {
                let rects = self.capture.occluding_rects();
                let focused = self.capture.target_window_focused();
                self.last_occluding_rects = rects;
                let should_hide = !focused || !self.last_occluding_rects.is_empty();
                if should_hide != self.hidden_for_occlusion {
                    self.hidden_for_occlusion = should_hide;
                    let _ = self.overlay.set_visible(!should_hide);
                }
            }
        }
    }

    pub fn tick(&mut self, now: Instant) -> Duration {
        if self.state.is_paused() {
            return Duration::from_millis(100);
        }

        let (geometry_moved, _geometry_resized) = self.sync_capture_geometry();
        self.sync_occlusion();
        let mut applied_async_translation = false;
        let mut sticky_followup = false;
        let prev_content_sig = sticky_content_signature(&self.sticky_subtitles);
        let frame_opt = self.capture.capture().ok();

        if let Some(resp) = self.worker.try_recv_latest() {
            if resp.scene_gen == self.state.scene_gen {
                record_turns_in_context_store(
                    &mut self.context_store,
                    resp.scene_gen,
                    &resp.context_blocks,
                    resp.classified_blocks.as_deref(),
                    &resp.translations,
                    resp.viewport_height,
                );
                let mut any_failed = false;
                let mut rejected_stale = false;
                let active_masks: Vec<Rect> = self
                    .self_capture_guard
                    .as_ref()
                    .map(|g| g.active_masks().to_vec())
                    .unwrap_or_default();
                for pending in resp.new_blocks {
                    let trans = resp
                        .context_blocks
                        .iter()
                        .zip(resp.translations.iter())
                        .find(|(cb, _)| {
                            cb.combined_text == pending.block.combined_text
                                && cb.top == pending.block.top
                        })
                        .map(|(_, tr)| tr.as_str())
                        .unwrap_or("");
                    if trans.trim().is_empty() {
                        any_failed = true;
                        continue;
                    }
                    let block_rect = pending.block.rect();
                    let mut bg_patch = pending.bg_patch;
                    let mut patch_sig = pending.patch_sig;
                    let mut border_sig = pending.border_sig;
                    let mut bg_rgba = pending.bg_rgba;
                    let mut bg_gradient = pending.bg_gradient;
                    let mut text_style = pending.text_style;
                    let mut palette = SurfacePalette::default();
                    if let Some(ref bsig) = border_sig {
                        palette.record(
                            bsig.clone(),
                            bg_patch.clone(),
                            bg_rgba,
                            bg_gradient,
                            text_style,
                        );
                    }
                    if let Some(ref live_frame) = frame_opt {
                        let occluded = active_masks
                            .iter()
                            .any(|&m| boxes_overlap(block_rect, m, 8));
                        if !occluded {
                            let live_patch_sig = region_patch_signature(live_frame, block_rect);
                            let live_border_sig = border_ring_signature(live_frame, block_rect, 20, &[]);
                            let patch_changed = match (&patch_sig, &live_patch_sig) {
                                (Some(prev), Some(curr)) => {
                                    has_significant_change(prev, curr, 200, 12, 6)
                                }
                                _ => false,
                            };
                            let polarity_flipped = match (&border_sig, &live_border_sig) {
                                (Some(prev), Some(curr)) => {
                                    border_ring_polarity_delta(prev, curr) != 0
                                }
                                _ => false,
                            };
                            let border_flipped = match (&border_sig, &live_border_sig) {
                                (Some(prev), Some(curr)) => !border_ring_matches(prev, curr),
                                _ => false,
                            };
                            let should_refresh_surface = if patch_changed {
                                let inverted_surface = match (&patch_sig, &live_patch_sig) {
                                    (Some(prev), Some(curr)) => {
                                        patch_changed_only_by_inverted_luma_transform(prev, curr)
                                    }
                                    _ => false,
                                };
                                if !polarity_flipped
                                    || pending.mask_mode != MaskMode::OpaqueFill
                                    || !inverted_surface
                                {
                                    rejected_stale = true;
                                    continue;
                                }
                                bg_patch = None;
                                true
                            } else if border_flipped {
                                bg_patch = if pending.mask_mode == MaskMode::InkPatch {
                                    sample_background_patch(live_frame, block_rect).map(Arc::new)
                                } else {
                                    None
                                };
                                true
                            } else {
                                false
                            };
                            if should_refresh_surface {
                                let sampled_style =
                                    sample_text_block_style(live_frame, block_rect);
                                bg_rgba = sampled_style.map(|s| s.bg_rgba);
                                bg_gradient = sampled_style.and_then(|s| s.bg_gradient);
                                text_style = sampled_style;
                                patch_sig = live_patch_sig;
                                border_sig = live_border_sig;
                                if let Some(ref bsig) = border_sig {
                                    palette.record(
                                        bsig.clone(),
                                        bg_patch.clone(),
                                        bg_rgba,
                                        bg_gradient,
                                        text_style,
                                    );
                                }
                            }
                        }
                    }
                    let (pos_x, pos_y, font_size, max_w, est_h) = compute_smart_placement(
                        &pending.block,
                        trans,
                        self.mon_w as i32,
                        self.mon_h as i32,
                        self.scan_offset,
                                            );
                    self.sticky_subtitles.retain(|s| {
                        !significant_overlap(s.src_rect, block_rect, 0.3)
                            && !same_row_superset(
                                s.src_rect,
                                block_rect,
                                &s.source_text,
                                &pending.block.combined_text,
                            )
                    });
                    self.sticky_subtitles.push(StickySubtitle {
                        bg_patch,
                        source_text: pending.block.combined_text.clone(),
                        trans: trans.to_string(),
                        src_rect: block_rect,
                        pos_x,
                        pos_y,
                        font_size,
                        max_width: max_w,
                        est_height: est_h,
                        src_patch_sig: patch_sig,
                        border_sig,
                        bg_rgba,
                        bg_gradient,
                        text_style,
                        surface_palette: palette,
                        underlay_sig: None,
                        right_tail_sig: None,
                        mask_mode: pending.mask_mode,
                        miss_count: 0,
                    });
                }
                self.state.accept_translation(
                    resp.scene_gen,
                    any_failed,
                    !self.sticky_subtitles.is_empty(),
                    now,
                );
                if rejected_stale {
                    self.state.needs_followup_scan = true;
                    self.state.last_img_sig = None;
                    self.settle_gate.reset();
                }
                sticky_followup = rejected_stale || any_failed;
                applied_async_translation = true;
            }
        }

        let deferred_peek_due = self
            .self_capture_guard
            .as_ref()
            .map(|g| g.is_deferred_peek_due( !self.sticky_subtitles.is_empty(), now))
            .unwrap_or(false);
        if frame_opt.is_none() && !applied_async_translation {
            return self.state.next_poll_delay(self.config.base_interval);
        }

        let mut frame_changed = false;
        let mut underlay_changed = false;
        let mut peek_outcome = PeekOutcome::None;
        let mut unmasked_scan = false;
        let mut style_refreshed = false;
        let mut paired_polarity_flip = false;
        let mut mutating_style_refreshed = false;
        let mut surface_only_rects: Vec<Rect> = Vec::new();
        let mut maybe_frame = frame_opt;
        if let Some(ref frame) = maybe_frame {
            let masks = self
                .self_capture_guard
                .as_ref()
                .map(|g| g.active_masks())
                .unwrap_or(&[]);
            let img_sig = compute_image_signature(frame, masks);
            if self.self_capture_guard.is_none() && self.config.pixel_settle_frames > 0 {
                let mut flipped_indices: Vec<usize> = Vec::new();
                let mut has_pos_flip = false;
                let mut has_neg_flip = false;
                if !self.sticky_subtitles.is_empty() {
                    for (idx, s) in self.sticky_subtitles.iter().enumerate() {
                        let Some(ref prev_border) = s.border_sig else {
                            continue;
                        };
                        let Some(curr_border) = border_ring_signature(frame, s.src_rect, 20, &[])
                        else {
                            continue;
                        };
                        match border_ring_polarity_delta(prev_border, &curr_border) {
                            1 => {
                                has_pos_flip = true;
                                flipped_indices.push(idx);
                            }
                            -1 => {
                                has_neg_flip = true;
                                flipped_indices.push(idx);
                            }
                            _ => {}
                        }
                    }
                }
                let is_paired_flip = has_pos_flip && has_neg_flip;
                if is_paired_flip {
                    paired_polarity_flip = true;
                    surface_only_rects = flipped_indices
                        .iter()
                        .filter_map(|&idx| self.sticky_subtitles.get(idx).map(|s| s.src_rect))
                        .collect();
                }

                let mut warm_palette_handled = false;
                if !flipped_indices.is_empty() && !self.state.must_scan(now) {
                    if try_swap_sticky_palette(&mut self.sticky_subtitles, &flipped_indices, |s| {
                        border_ring_signature(frame, s.src_rect, 20, &[])
                    }) {
                        style_refreshed = true;
                        let excluded: Vec<Rect> = flipped_indices
                            .iter()
                            .filter_map(|&idx| self.sticky_subtitles.get(idx))
                            .map(|s| Rect {
                                left: 0,
                                top: (s.src_rect.top - 24).max(0),
                                right: frame.width as i32,
                                bottom: (s.src_rect.bottom + 24).min(frame.height as i32),
                            })
                            .collect();
                        let outside_changed = self
                            .state
                            .last_img_sig
                            .as_deref()
                            .map(|prev| {
                                has_change_outside_rects(
                                    prev,
                                    &img_sig,
                                    frame.width,
                                    frame.height,
                                    &excluded,
                                    12,
                                    8,
                                )
                            })
                            .unwrap_or(true);
                        if !outside_changed {
                            peek_outcome = PeekOutcome::PaletteSwapped;
                            self.settle_gate.sync_idle(img_sig.clone());
                            self.state.last_img_sig = Some(img_sig.clone());
                            warm_palette_handled = true;
                        }
                    }
                }

                let mut drifted_indices: Vec<(usize, Vec<u8>)> = Vec::new();
                if flipped_indices.is_empty()
                    && !self.sticky_subtitles.is_empty()
                    && !self.state.must_scan(now)
                {
                    for (idx, s) in self.sticky_subtitles.iter().enumerate() {
                        if s.mask_mode == MaskMode::Ignore {
                            continue;
                        }
                        let Some(ref prev_border) = s.border_sig else {
                            continue;
                        };
                        let Some(curr_border) = border_ring_signature(frame, s.src_rect, 20, &[])
                        else {
                            continue;
                        };
                        if border_ring_luma_drift(prev_border, &curr_border) >= 6 {
                            drifted_indices.push((idx, curr_border));
                        }
                    }
                }
                if !drifted_indices.is_empty() {
                    let excluded: Vec<Rect> = drifted_indices
                        .iter()
                        .filter_map(|(idx, _)| self.sticky_subtitles.get(*idx))
                        .map(|s| Rect {
                            left: 0,
                            top: (s.src_rect.top - 24).max(0),
                            right: frame.width as i32,
                            bottom: (s.src_rect.bottom + 24).min(frame.height as i32),
                        })
                        .collect();
                    for (idx, curr_border) in drifted_indices {
                        if let Some(sub) = self.sticky_subtitles.get_mut(idx) {
                            refresh_subtitle_surface_from_clean_frame(sub, frame, curr_border);
                        }
                    }
                    style_refreshed = true;
                    let outside_changed = self
                        .state
                        .last_img_sig
                        .as_deref()
                        .map(|prev| {
                            has_change_outside_rects(
                                prev,
                                &img_sig,
                                frame.width,
                                frame.height,
                                &excluded,
                                12,
                                8,
                            )
                        })
                        .unwrap_or(false);
                    if !outside_changed {
                        peek_outcome = PeekOutcome::PaletteSwapped;
                        self.settle_gate.sync_idle(img_sig.clone());
                        self.state.last_img_sig = Some(img_sig.clone());
                        warm_palette_handled = true;
                    }
                }

                if !warm_palette_handled {
                    match self
                        .settle_gate
                        .observe(img_sig.clone(), frame.width, frame.height)
                    {
                        SettleDecision::Mutating { .. } => {
                            self.state.last_img_sig = Some(img_sig);
                            if self.state.must_scan(now) {
                                frame_changed = true;
                            } else if style_refreshed {
                                mutating_style_refreshed = true;
                            } else if is_paired_flip {
                                for &idx in &flipped_indices {
                                    if let Some(sub) = self.sticky_subtitles.get_mut(idx) {
                                        if let Some(curr_border) =
                                            border_ring_signature(frame, sub.src_rect, 20, &[])
                                        {
                                            refresh_subtitle_surface_from_clean_frame(
                                                sub,
                                                frame,
                                                curr_border,
                                            );
                                        }
                                    }
                                }
                                style_refreshed = true;
                                mutating_style_refreshed = true;
                            } else if !applied_async_translation && !geometry_moved {
                                return Duration::from_millis(30).min(self.config.base_interval);
                            }
                        }
                        SettleDecision::RunOcr { .. } => {
                            frame_changed = true;
                            self.state.last_img_sig = Some(img_sig);
                        }
                        SettleDecision::Idle => {
                            self.state.last_img_sig = Some(img_sig);
                            if !self.state.must_scan(now)
                                && !applied_async_translation
                                && !geometry_moved
                            {
                                return self.state.next_poll_delay(self.config.base_interval);
                            }
                        }
                    }
                }
            } else {
                frame_changed = self
                    .state
                    .last_img_sig
                    .as_ref()
                    .map(|prev| has_significant_change(prev, &img_sig, 450, 12, 8))
                    .unwrap_or(true);
                underlay_changed = true
                    && !self.sticky_subtitles.is_empty()
                    && self
                        .self_capture_guard
                        .as_ref()
                        .map(|g| g.underlay_changed(frame, &self.sticky_subtitles))
                        .unwrap_or(false);
                if underlay_changed {
                    frame_changed = true;
                }
                if self.self_capture_guard.is_none() && !self.sticky_subtitles.is_empty() {
                    let mut flipped_indices: Vec<usize> = Vec::new();
                    let mut has_pos_flip = false;
                    let mut has_neg_flip = false;
                    for (idx, s) in self.sticky_subtitles.iter().enumerate() {
                        let Some(ref prev_border) = s.border_sig else {
                            continue;
                        };
                        let Some(curr_border) = border_ring_signature(frame, s.src_rect, 20, &[])
                        else {
                            continue;
                        };
                        match border_ring_polarity_delta(prev_border, &curr_border) {
                            1 => {
                                has_pos_flip = true;
                                flipped_indices.push(idx);
                            }
                            -1 => {
                                has_neg_flip = true;
                                flipped_indices.push(idx);
                            }
                            _ => {}
                        }
                    }
                    if has_pos_flip && has_neg_flip {
                        paired_polarity_flip = true;
                        surface_only_rects = flipped_indices
                            .iter()
                            .filter_map(|&idx| self.sticky_subtitles.get(idx).map(|s| s.src_rect))
                            .collect();
                        let swapped = try_swap_sticky_palette(
                            &mut self.sticky_subtitles,
                            &flipped_indices,
                            |s| border_ring_signature(frame, s.src_rect, 20, &[]),
                        );
                        if swapped {
                            style_refreshed = true;
                            let excluded: Vec<Rect> = flipped_indices
                                .iter()
                                .filter_map(|&idx| self.sticky_subtitles.get(idx))
                                .map(|s| Rect {
                                    left: 0,
                                    top: (s.src_rect.top - 24).max(0),
                                    right: frame.width as i32,
                                    bottom: (s.src_rect.bottom + 24).min(frame.height as i32),
                                })
                                .collect();
                            let outside_changed = self
                                .state
                                .last_img_sig
                                .as_deref()
                                .map(|prev| {
                                    has_change_outside_rects(
                                        prev,
                                        &img_sig,
                                        frame.width,
                                        frame.height,
                                        &excluded,
                                        12,
                                        8,
                                    )
                                })
                                .unwrap_or(true);
                            if !outside_changed {
                                peek_outcome = PeekOutcome::PaletteSwapped;
                                frame_changed = false;
                                self.settle_gate.sync_idle(img_sig.clone());
                            } else {
                                frame_changed = true;
                            }
                        } else {
                            frame_changed = true;
                        }
                    }
                }
                if !frame_changed
                    && !style_refreshed
                    && !self.state.must_scan(now)
                    && !deferred_peek_due
                    && !applied_async_translation
                    && !geometry_moved
                {
                    return self.state.next_poll_delay(self.config.base_interval);
                }
                self.state.last_img_sig = Some(img_sig);
            }
        }

        let mut clean_frame_for_settle: Option<Frame> = None;
        let raw_blocks = if let Some(mut frame) = maybe_frame
            .take()
            .filter(|_| frame_changed || self.state.must_scan(now) || deferred_peek_due)
        {
            let mut cleared_transient_border_peek = false;
            if let Some(ref mut guard) = self.self_capture_guard {
                if (frame_changed || deferred_peek_due)
                    && !self.sticky_subtitles.is_empty()
                {
                    let eviction_peek_due = guard.is_eviction_peek_due( true, now);
                    let dirty_indices = guard.dirty_subtitle_indices(&frame, &self.sticky_subtitles);
                    let mut has_pos_flip = false;
                    let mut has_neg_flip = false;
                    let mut flipped_indices: Vec<usize> = Vec::new();
                    for &idx in &dirty_indices {
                        if let Some(s) = self.sticky_subtitles.get(idx) {
                            match guard.border_polarity_delta(&frame, s) {
                                1 => {
                                    has_pos_flip = true;
                                    flipped_indices.push(idx);
                                }
                                -1 => {
                                    has_neg_flip = true;
                                    flipped_indices.push(idx);
                                }
                                _ => {}
                            }
                        }
                    }
                    let high_confidence_flip = has_pos_flip && has_neg_flip;
                    if high_confidence_flip {
                        paired_polarity_flip = true;
                        surface_only_rects = flipped_indices
                            .iter()
                            .filter_map(|&idx| self.sticky_subtitles.get(idx).map(|s| s.src_rect))
                            .collect();
                    }
                    if !dirty_indices.is_empty()
                        && !eviction_peek_due
                        && (high_confidence_flip || has_pos_flip || has_neg_flip)
                        && try_swap_sticky_palette(
                            &mut self.sticky_subtitles,
                            &dirty_indices,
                            |s| {
                                let border_rect = guard.effective_border_rect(s.src_rect);
                                border_ring_signature(
                                    &frame,
                                    border_rect,
                                    20,
                                    guard.active_masks(),
                                )
                            },
                        )
                    {
                        guard.pending_border_peek = false;
                        style_refreshed = true;
                        peek_outcome = PeekOutcome::PaletteSwapped;
                    }
                    if !peek_outcome.is_palette_swapped()
                        && (underlay_changed || !dirty_indices.is_empty() || eviction_peek_due)
                    {
                        if (underlay_changed && guard.should_peek_for_underlay(now))
                            || high_confidence_flip
                            || guard.should_peek_inplace(true, now)
                        {
                            guard.pending_border_peek = false;
                            guard.pending_eviction_peek = false;
                            let use_selective = !dirty_indices.is_empty()
                                && dirty_indices.len() < self.sticky_subtitles.len()
                                && !eviction_peek_due;
                            if use_selective {
                                let dirty_rects: Vec<Rect> = dirty_indices
                                    .iter()
                                    .filter_map(|&idx| {
                                        self.sticky_subtitles.get(idx).map(|s| s.src_rect)
                                    })
                                    .collect();
                                let (clean_opt, mut clean_masks) = guard
                                    .capture_selective_unmasked_frame(
                                        &mut self.capture,
                                        &mut self.overlay,
                                        &self.sticky_subtitles,
                                        &dirty_indices,
                                        self.scan_offset,
                                    );
                                match clean_opt {
                                    Some(clean_frame) => {
                                        for &idx in &dirty_indices {
                                            if let Some(sub) = self.sticky_subtitles.get_mut(idx) {
                                                sub.underlay_sig = None;
                                            }
                                        }
                                        for (idx, s) in self.sticky_subtitles.iter().enumerate() {
                                            if !dirty_indices.contains(&idx) {
                                                clean_masks.push(s.src_rect);
                                            }
                                        }
                                        frame = clean_frame;
                                        unmasked_scan = true;
                                        peek_outcome = PeekOutcome::SelectiveRevealed {
                                            clean_masks,
                                            dirty_rects,
                                        };
                                    }
                                    None => {
                                        self.restore_full_overlay();
                                        self.state.last_img_sig = None;
                                        self.state.needs_followup_scan = true;
                                        return self
                                            .state
                                            .next_poll_delay(self.config.base_interval);
                                    }
                                }
                            } else {
                                let (clean_opt, kept_hidden) = guard.capture_unmasked_inplace_frame(
                                    &mut self.capture,
                                    &mut self.overlay,
                                    &self.sticky_subtitles,
                                );
                                match clean_opt {
                                    Some(clean_frame) => {
                                        frame = clean_frame;
                                        unmasked_scan = true;
                                        peek_outcome = PeekOutcome::FullRevealed;
                                    }
                                    None => {
                                        if kept_hidden {
                                            let _ = self.overlay.set_visible(true);
                                        }
                                        self.state.last_img_sig = None;
                                        self.state.needs_followup_scan = true;
                                        return self
                                            .state
                                            .next_poll_delay(self.config.base_interval);
                                    }
                                }
                            }
                        } else {
                            guard.mark_border_changed();
                        }
                    } else if !peek_outcome.is_palette_swapped() && deferred_peek_due {
                        guard.pending_border_peek = false;
                        cleared_transient_border_peek = true;
                    }
                }
            }

            if style_refreshed && !peek_outcome.has_revealed_frame() {
                self.last_raw_blocks.clone()
            } else {

            if cleared_transient_border_peek && !frame_changed && !self.state.must_scan(now) {
                return self.state.next_poll_delay(self.config.base_interval);
            }

            let mut ocr_masks = match &peek_outcome {
                PeekOutcome::SelectiveRevealed { clean_masks, .. } => clean_masks.clone(),
                PeekOutcome::FullRevealed
                | PeekOutcome::PaletteSwapped
                | PeekOutcome::None => self
                    .self_capture_guard
                    .as_ref()
                    .map(|g| g.ocr_masks(&self.sticky_subtitles, peek_outcome.is_full_reveal()))
                    .unwrap_or_default(),
            };
            ocr_masks.extend(surface_only_rects.iter().copied());

            let mut raw_blocks = match self.read_and_process_blocks(&frame, &ocr_masks) {
                Ok(b) => b,
                Err(e) => {
                    if peek_outcome.is_full_reveal() {
                        let _ = self.overlay.set_visible(true);
                    } else if peek_outcome.is_selective_reveal() {
                        self.restore_full_overlay();
                    }
                    warn!("OCR failed: {e}");
                    return self.state.next_poll_delay(self.config.base_interval);
                }
            };

            let (mut stable_blocks, mut p_scan) = self.tracker.update(&raw_blocks, |b| {
                let txt = b.combined_text.trim();
                txt.chars().count() >= 4
                    && self
                        .translator
                        .as_ref()
                        .map(|t| {
                            t.is_translation_cached(
                                txt,
                                &self.config.source_lang,
                                &self.config.target_lang,
                            )
                        })
                        .unwrap_or(false)
            });

            let mut rec = {
                let guard_ref = self.self_capture_guard.as_ref();
                let inplace_covered =
                    guard_ref.is_some() && !peek_outcome.has_revealed_frame();
                let selective_dirty_rects: Option<&[Rect]> = match &peek_outcome {
                    PeekOutcome::SelectiveRevealed { dirty_rects, .. } => {
                        Some(dirty_rects.as_slice())
                    }
                    _ => None,
                };
                let evidence = build_frame_evidence(
                    &self.sticky_subtitles,
                    &frame,
                    guard_ref,
                    inplace_covered,
                    selective_dirty_rects,
                    &surface_only_rects,
                );
                self.reconciler.reconcile(
                    &self.sticky_subtitles,
                    &raw_blocks,
                    &stable_blocks,
                    &evidence,
                )
            };

            if !peek_outcome.has_revealed_frame() {
                let should_peek_intrusion = self
                    .self_capture_guard
                    .as_mut()
                    .map(|g| {
                        g.should_peek_for_intrusion(&self.sticky_subtitles, &raw_blocks, now)
                    })
                    .unwrap_or(false);
                if should_peek_intrusion {
                    if let Some(ref mut guard) = self.self_capture_guard {
                        guard.pending_border_peek = false;
                        guard.pending_eviction_peek = false;
                    }
                    let (clean_frame, kept_hidden) = self
                        .self_capture_guard
                        .as_mut()
                        .map(|g| {
                            g.capture_unmasked_inplace_frame(
                                &mut self.capture,
                                &mut self.overlay,
                                &self.sticky_subtitles,
                            )
                        })
                        .unwrap_or((None, false));
                    if let Some(clean_frame) = clean_frame {
                        frame = clean_frame;
                        unmasked_scan = true;
                        peek_outcome = PeekOutcome::FullRevealed;
                        if let Ok(rb) = self.read_and_process_blocks(&frame, &[]) {
                            raw_blocks = rb;
                            let (sb, p2) = self.tracker.update(&raw_blocks, |b| {
                                let txt = b.combined_text.trim();
                                txt.chars().count() >= 4
                                    && self
                                        .translator
                                        .as_ref()
                                        .map(|t| {
                                            t.is_translation_cached(
                                                txt,
                                                &self.config.source_lang,
                                                &self.config.target_lang,
                                            )
                                        })
                                        .unwrap_or(false)
                            });
                            stable_blocks = sb;
                            p_scan = p2;
                            let evidence = build_frame_evidence(
                                &self.sticky_subtitles,
                                &frame,
                                None,
                                false,
                                None,
                                &surface_only_rects,
                            );
                            rec = self.reconciler.reconcile(
                                &self.sticky_subtitles,
                                &raw_blocks,
                                &stable_blocks,
                                &evidence,
                            );
                        }
                    } else {
                        if kept_hidden {
                            let _ = self.overlay.set_visible(true);
                        }
                        self.state.last_img_sig = None;
                        self.state.needs_followup_scan = true;
                        return self.state.next_poll_delay(self.config.base_interval);
                    }
                }
            }

            let prev_rects: Vec<(String, String, Rect)> = self
                .sticky_subtitles
                .iter()
                .map(|s| (s.source_text.clone(), s.trans.clone(), s.src_rect))
                .collect();
            self.sticky_subtitles = rec.surviving;
            let frame_is_clean = self.self_capture_guard.is_none() || unmasked_scan;
            if frame_is_clean {
                let selective_dirty_rects: Option<&[Rect]> = match &peek_outcome {
                    PeekOutcome::SelectiveRevealed { dirty_rects, .. } => {
                        Some(dirty_rects.as_slice())
                    }
                    _ => None,
                };
                let mut indices_to_refresh = rec.refreshed_indices.clone();
                if paired_polarity_flip || self.self_capture_guard.is_none() {
                    for (idx, sub) in self.sticky_subtitles.iter().enumerate() {
                        if indices_to_refresh.contains(&idx)
                            || sub.mask_mode == MaskMode::Ignore
                        {
                            continue;
                        }
                        let allowed_in_frame = selective_dirty_rects
                            .map(|rects| rects.iter().any(|&r| r == sub.src_rect))
                            .unwrap_or(true);
                        if !allowed_in_frame {
                            continue;
                        }
                        let polarity_flipped = match &sub.border_sig {
                            Some(prev_border) => self
                                .self_capture_guard
                                .as_ref()
                                .and_then(|g| g.border_sig_for_block(&frame, sub.src_rect))
                                .or_else(|| border_ring_signature(&frame, sub.src_rect, 20, &[]))
                                .map(|curr| border_ring_polarity_delta(prev_border, &curr) != 0)
                                .unwrap_or(false),
                            None => false,
                        };
                        if polarity_flipped {
                            indices_to_refresh.push(idx);
                        }
                    }
                }
                for idx in indices_to_refresh {
                    if let Some(sub) = self.sticky_subtitles.get_mut(idx) {
                        let prev_rect = prev_rects
                            .iter()
                            .find(|(source, trans, _)| {
                                *source == sub.source_text && *trans == sub.trans
                            })
                            .map(|(_, _, rect)| *rect)
                            .unwrap_or(sub.src_rect);
                        let geometry_changed = rect_geometry_changed(prev_rect, sub.src_rect);
                        let polarity_flipped = match &sub.border_sig {
                            Some(prev_border) => self
                                .self_capture_guard
                                .as_ref()
                                .and_then(|g| g.border_sig_for_block(&frame, sub.src_rect))
                                .or_else(|| border_ring_signature(&frame, sub.src_rect, 20, &[]))
                                .map(|curr| border_ring_polarity_delta(prev_border, &curr) != 0)
                                .unwrap_or(false),
                            None => false,
                        };
                        let old_bg = sub.bg_rgba;
                        let old_fg = sub.text_style.and_then(|style| style.fg_rgb);
                        let sampled_style = sample_text_block_style(&frame, sub.src_rect);
                        let new_bg = sampled_style.as_ref().map(|style| style.bg_rgba);
                        let bg_materially_changed = match (old_bg, new_bg) {
                            (Some(a), Some(b)) => (0..3).any(|c| a[c].abs_diff(b[c]) >= 18),
                            (None, None) => false,
                            _ => true,
                        };
                        let new_fg = sampled_style
                            .as_ref()
                            .and_then(|style| style.fg_rgb);
                        let fg_materially_changed = match (old_fg, new_fg) {
                            (Some(a), Some(b)) => (0..3).any(|c| a[c].abs_diff(b[c]) >= 24),
                            (None, None) => false,
                            _ => true,
                        };
                        if !geometry_changed
                            && !polarity_flipped
                            && !bg_materially_changed
                            && !fg_materially_changed
                        {
                            continue;
                        }
                        let new_patch = if sub.mask_mode == MaskMode::InkPatch {
                            sample_background_patch(&frame, sub.src_rect).map(Arc::new)
                        } else {
                            None
                        };
                        if new_patch.is_some() || sub.bg_patch.is_some() {
                            sub.bg_patch = new_patch;
                            style_refreshed = true;
                        }
                        if let Some(sampled_style) = sampled_style {
                            sub.bg_rgba = Some(sampled_style.bg_rgba);
                            sub.bg_gradient = sampled_style.bg_gradient;
                            sub.text_style = Some(sampled_style);
                            style_refreshed = true;
                        }
                        if geometry_changed {
                            if let Some(rb) = raw_blocks.iter().find(|rb| {
                                significant_overlap(rb.rect(), sub.src_rect, 0.3)
                                    || same_row_superset(
                                        rb.rect(),
                                        sub.src_rect,
                                        &rb.combined_text,
                                        &sub.source_text,
                                    )
                            }) {
                                let stable_block = DialogueBlock {
                                    lines: Vec::new(),
                                    left: sub.src_rect.left,
                                    top: sub.src_rect.top,
                                    right: sub.src_rect.right,
                                    bottom: sub.src_rect.bottom,
                                    combined_text: sub.source_text.clone(),
                                    avg_line_height: rb.avg_line_height,
                                };
                                let (pos_x, pos_y, font_size, max_w, est_h) =
                                    compute_smart_placement(
                                        &stable_block,
                                        &sub.trans,
                                        self.mon_w as i32,
                                        self.mon_h as i32,
                                        self.scan_offset,
                                    );
                                sub.pos_x = pos_x;
                                sub.pos_y = pos_y;
                                sub.font_size = font_size;
                                sub.max_width = max_w;
                                sub.est_height = est_h;
                                style_refreshed = true;
                            }
                        }
                        if let Some(border_sig) = self
                            .self_capture_guard
                            .as_ref()
                            .and_then(|g| g.border_sig_for_block(&frame, sub.src_rect))
                            .or_else(|| border_ring_signature(&frame, sub.src_rect, 20, &[]))
                        {
                            sub.surface_palette.insert(SurfaceSample {
                                polarity: SurfacePolarity::from_bg_rgba(sub.bg_rgba),
                                border_sig: border_sig.clone(),
                                bg_patch: sub.bg_patch.clone(),
                                bg_rgba: sub.bg_rgba,
                                bg_gradient: sub.bg_gradient,
                                text_style: sub.text_style,
                            });
                            sub.border_sig = Some(border_sig);
                            sub.underlay_sig = None;
                        }
                    }
                }
            }
            if rec.removed_any && !self.sticky_subtitles.is_empty() && !unmasked_scan {
                if let Some(ref mut guard) = self.self_capture_guard {
                    guard.mark_eviction_peek();
                }
            }
            if rec.removed_any
                || (self.sticky_subtitles.is_empty()
                    && raw_blocks.is_empty()
                    && self.state.in_flight_key.is_some())
            {
                self.state.on_scene_cleared();
                self.worker.cancel_below(self.state.scene_gen);
            }

            if !rec.new_blocks.is_empty() {
                let request_sig: String = rec
                    .new_blocks
                    .iter()
                    .map(|b| format!("{}@{}", b.combined_text, b.top))
                    .collect::<Vec<_>>()
                    .join("|");
                if let Some(scene_gen) = self.state.begin_translation(request_sig) {
                    let context_blocks = if stable_blocks.len() >= rec.new_blocks.len() {
                        stable_blocks.clone()
                    } else {
                        rec.new_blocks.clone()
                    };
                    let req_classified = resolve_classified_blocks(
                        &context_blocks,
                        &self.last_classified_blocks,
                        self.scan_h as i32,
                    );
                    let present_speakers = present_speakers_from_classified(&req_classified);
                    let context_pack = self.context_store.assemble(
                        &present_speakers,
                        scene_gen,
                        DEFAULT_CONTEXT_BUDGET_CHARS,
                    );
                    let pending_blocks: Vec<PendingTranslationBlock> = rec
                        .new_blocks
                        .iter()
                        .map(|block| {
                            let role = req_classified
                                .iter()
                                .find(|cb| {
                                    cb.block.combined_text == block.combined_text
                                        && cb.block.top == block.top
                                        && cb.block.left == block.left
                                })
                                .or_else(|| {
                                    req_classified.iter().find(|cb| {
                                        significant_overlap(cb.block.rect(), block.rect(), 0.5)
                                    })
                                })
                                .map(|cb| cb.role.as_str())
                                .unwrap_or("dialogue");
                            let mask_mode = MaskMode::from_role(role);
                            let sampled_style = sample_text_block_style(&frame, block.rect());
                            PendingTranslationBlock {
                                bg_patch: if mask_mode != MaskMode::Ignore {
                                    sample_background_patch(&frame, block.rect()).map(Arc::new)
                                } else {
                                    None
                                },
                                patch_sig: region_patch_signature(&frame, block.rect()),
                                border_sig: border_ring_signature(&frame, block.rect(), 20, &[]),
                                bg_rgba: sampled_style.map(|s| s.bg_rgba),
                                bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
                                text_style: sampled_style,
                                mask_mode,
                                block: block.clone(),
                            }
                        })
                        .collect();
                    self.worker.submit(TranslationRequest {
                        scene_gen,
                        context_blocks,
                        classified_blocks: Some(req_classified),
                        context_pack: Some(context_pack),
                        new_blocks: pending_blocks,
                        viewport_height: self.scan_h as i32,
                        source_lang: self.config.source_lang.clone(),
                        target_lang: self.config.target_lang.clone(),
                        proved_speaker_slot: self.vn_layout.has_proved_speaker_slot(),
                    });
                }
            }

            self.state.update_after_reconcile(
                p_scan,
                rec.needs_followup_scan || (sticky_followup && rec.new_blocks.is_empty()),
                !self.sticky_subtitles.is_empty(),
            );
            self.last_raw_blocks = raw_blocks.clone();
            clean_frame_for_settle = Some(frame);
            raw_blocks
            }
        } else {
            clean_frame_for_settle = maybe_frame.take();
            self.last_raw_blocks.clone()
        };

        let mut source_obstacles: Vec<Rect> = self
            .sticky_subtitles
            .iter()
            .map(|s| {
                Rect::from_xywh(
                    self.scan_offset.0 + s.src_rect.left,
                    self.scan_offset.1 + s.src_rect.top,
                    s.src_rect.width(),
                    s.src_rect.height(),
                )
            })
            .collect();
        for rb in &raw_blocks {
            source_obstacles.push(Rect::from_xywh(
                self.scan_offset.0 + rb.left,
                self.scan_offset.1 + rb.top,
                rb.width(),
                rb.height(),
            ));
        }

        let text_sig: String = self
            .sticky_subtitles
            .iter()
            .map(|s| {
                format!(
                    "{}@{},{}:{}",
                    s.source_text,
                    s.pos_x / 8,
                    s.pos_y / 8,
                    s.trans
                )
            })
            .collect::<Vec<_>>()
            .join("|");

        if text_sig == self.state.last_text_hash && !style_refreshed {
            if peek_outcome.is_full_reveal() {
                let _ = self.overlay.set_visible(true);
            }
            if peek_outcome.is_selective_reveal() {
                let underlay_self_capture = self.self_capture_guard.is_some();
                let mut restore_items: Vec<OverlayItem> = self
                    .sticky_subtitles
                    .iter()
                    .map(|s| build_overlay_item(s, self.scan_offset, underlay_self_capture))
                    .collect();
                if let Ok(new_masks) = self.overlay.update_subtitles(
                    &mut restore_items,
                    &source_obstacles,
                    self.scan_offset,
                ) {
                    if let Some(ref mut guard) = self.self_capture_guard {
                        guard.update_masks(new_masks, 0);
                        let (sig_opt, flipped) = guard.settle_after_render(
                            &mut self.capture,
                            &mut self.sticky_subtitles,
                            clean_frame_for_settle.as_ref(),
                            false,
                            now,
                        );
                        if let Some(sig) = sig_opt {
                            self.state.last_img_sig = Some(sig);
                        }
                        if flipped {
                            self.state.needs_followup_scan = true;
                        } else {
                            guard.record_peek_backoff(now);
                        }
                    }
                }
            } else if peek_outcome.has_revealed_frame() {
                if let Some(ref mut guard) = self.self_capture_guard {
                    let (sig_opt, flipped) = guard.settle_after_render(
                        &mut self.capture,
                        &mut self.sticky_subtitles,
                        clean_frame_for_settle.as_ref(),
                        peek_outcome.is_full_reveal(),
                        now,
                    );
                    if let Some(sig) = sig_opt {
                        self.state.last_img_sig = Some(sig);
                    }
                    if flipped {
                        self.state.needs_followup_scan = true;
                    } else {
                        guard.record_peek_backoff(now);
                    }
                }
            }
            return self.state.next_poll_delay(self.config.base_interval);
        }

        let content_changed =
            sticky_content_signature(&self.sticky_subtitles) != prev_content_sig;
        self.state.last_text_hash = text_sig;
        if let Some(ref mut guard) = self.self_capture_guard {
            if peek_outcome.has_revealed_frame() && !content_changed {
                guard.record_peek_backoff(now);
            } else {
                guard.record_render_committed(
                    !self.sticky_subtitles.is_empty(),
                    peek_outcome.is_full_reveal(),
                    content_changed,
                    now,
                );
            }
        }

        let underlay_self_capture = self.self_capture_guard.is_some();
        let mut items_to_render: Vec<OverlayItem> = self
            .sticky_subtitles
            .iter()
            .map(|s| build_overlay_item(s, self.scan_offset, underlay_self_capture))
            .collect();

        let prev_mask_count = if unmasked_scan {
            0
        } else {
            self.self_capture_guard
                .as_ref()
                .map(|g| g.active_masks().len())
                .unwrap_or(0)
        };

        let update_res = self.overlay.update_subtitles(
            &mut items_to_render,
            &source_obstacles,
                        self.scan_offset,
        );
        if peek_outcome.is_full_reveal() {
            let _ = self.overlay.set_visible(true);
        }
        if let Ok(new_masks) = update_res {
            if let Some(ref mut guard) = self.self_capture_guard {
                let mask_shrunk = guard.update_masks(new_masks, prev_mask_count);
                let (sig_opt, flipped) = guard.settle_after_render(
                    &mut self.capture,
                    &mut self.sticky_subtitles,
                    clean_frame_for_settle.as_ref(),
                    peek_outcome.is_full_reveal(),
                    now,
                );
                if let Some(sig) = sig_opt {
                    self.state.last_img_sig = Some(sig);
                }
                if mask_shrunk || flipped {
                    self.state.needs_followup_scan = true;
                }
            }
        }

        if mutating_style_refreshed {
            Duration::from_millis(16).min(self.config.base_interval)
        } else {
            self.state.next_poll_delay(self.config.base_interval)
        }
    }

    pub fn shutdown(&mut self) {
        self.worker.signal_shutdown();
        self.overlay.shutdown();
    }
}

pub struct TextPipeSession<R> {
    overlay: R,
    worker: TranslationWorker,
    translator: Option<Arc<TranslatorService>>,
    normalizer: TextPipeNormalizer,
    source_lang: String,
    target_lang: String,
    mon_w: u32,
    mon_h: u32,
    calibrated_box: Option<Rect>,
    scene_gen: u64,
    context_store: ContextStore,
    paused: bool,
    last_resp: Option<TranslationResponse>,
}

impl<R: OverlayRenderer> TextPipeSession<R> {
    pub fn new(
        overlay: R,
        translator: Arc<TranslatorService>,
        source_lang: impl Into<String>,
        target_lang: impl Into<String>,
        mon_w: u32,
        mon_h: u32,
        calibrated_box: Option<Rect>,
    ) -> Self {
        let worker = TranslationWorker::spawn(Arc::clone(&translator));
        Self::with_worker(
            overlay,
            worker,
            Some(translator),
            source_lang,
            target_lang,
            mon_w,
            mon_h,
            calibrated_box,
        )
    }

    pub fn with_worker(
        overlay: R,
        worker: TranslationWorker,
        translator: Option<Arc<TranslatorService>>,
        source_lang: impl Into<String>,
        target_lang: impl Into<String>,
        mon_w: u32,
        mon_h: u32,
        calibrated_box: Option<Rect>,
    ) -> Self {
        let src = source_lang.into();
        let require_cjk = matches!(src.to_ascii_lowercase().as_str(), "ja" | "jp" | "jpn");
        let profile = translator
            .as_ref()
            .and_then(|t| t.profile.clone())
            .unwrap_or_default();
        Self {
            overlay,
            worker,
            translator,
            normalizer: TextPipeNormalizer::new(require_cjk),
            source_lang: src,
            target_lang: target_lang.into(),
            mon_w,
            mon_h,
            calibrated_box,
            scene_gen: 0,
            context_store: ContextStore::for_profile(profile),
            paused: false,
            last_resp: None,
        }
    }

    pub fn context_store(&self) -> &ContextStore {
        &self.context_store
    }

    pub fn set_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused {
            return false;
        }
        self.paused = paused;
        if paused {
            self.scene_gen += 1;
            self.worker.cancel_below(self.scene_gen);
            let _ = self
                .overlay
                .update_subtitles(&mut [], &[], (0, 0));
        } else if let Some(ref resp) = self.last_resp {
            let resp = resp.clone();
            self.render_response(&resp);
        }
        true
    }


    pub fn ingest_raw(&mut self, raw_payload: &str) -> bool {
        if self.paused {
            return false;
        }
        let incoming = match self.normalizer.ingest(raw_payload) {
            TextPipeEvent::Dialogue(d) => d,
            TextPipeEvent::IgnoredDuplicate | TextPipeEvent::IgnoredNoise => return false,
        };
        let blocks = dialogue_to_anchored_blocks(
            &incoming,
            self.mon_w as i32,
            self.mon_h as i32,
            self.calibrated_box,
        );
        let has_speaker = incoming.speaker.is_some();
        let classified_blocks: Vec<ClassifiedBlock> = blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| {
                if has_speaker && idx == 0 {
                    ClassifiedBlock {
                        block: block.clone(),
                        role: BlockRole::Speaker,
                        speaker: None,
                    }
                } else {
                    ClassifiedBlock {
                        block: block.clone(),
                        role: BlockRole::Dialogue,
                        speaker: incoming.speaker.clone(),
                    }
                }
            })
            .collect();
        self.scene_gen += 1;
        let present_speakers = present_speakers_from_classified(&classified_blocks);
        let context_pack = self.context_store.assemble(
            &present_speakers,
            self.scene_gen,
            DEFAULT_CONTEXT_BUDGET_CHARS,
        );
        let pending: Vec<PendingTranslationBlock> = blocks
            .iter()
            .cloned()
            .map(|block| PendingTranslationBlock {
                bg_patch: None,
                block,
                patch_sig: None,
                border_sig: None,
                bg_rgba: Some([14, 15, 22, 238]),
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::OpaqueFill,
            })
            .collect();
        self.worker.submit(TranslationRequest {
            scene_gen: self.scene_gen,
            context_blocks: blocks,
            classified_blocks: Some(classified_blocks),
            context_pack: Some(context_pack),
            new_blocks: pending,
            viewport_height: self.mon_h as i32,
            source_lang: self.source_lang.clone(),
            target_lang: self.target_lang.clone(),
            proved_speaker_slot: false,
        });
        true
    }

    pub fn poll_render(&mut self) -> bool {
        let Some(resp) = self.worker.try_recv_latest() else {
            return false;
        };
        if resp.scene_gen != self.scene_gen || self.paused {
            return false;
        }
        record_turns_in_context_store(
            &mut self.context_store,
            resp.scene_gen,
            &resp.context_blocks,
            resp.classified_blocks.as_deref(),
            &resp.translations,
            self.mon_h as i32,
        );
        let any_failed = resp.translations.iter().any(|t| t.trim().is_empty());
        let rendered = self.render_response(&resp);
        self.last_resp = Some(resp);
        if rendered && !any_failed {
            if let Some(ref translator) = self.translator {
                translator.save_persistent_cache();
            }
        }
        rendered
    }

    pub fn dismiss(&mut self) {
        self.scene_gen += 1;
        self.worker.cancel_below(self.scene_gen);
        self.last_resp = None;
        let _ = self
            .overlay
            .update_subtitles(&mut [], &[], (0, 0));
    }

    fn render_response(&mut self, resp: &TranslationResponse) -> bool {
        let mut items = Vec::with_capacity(resp.new_blocks.len());
        let mut obstacles = Vec::with_capacity(resp.new_blocks.len());
        for (pending, tr) in resp.new_blocks.iter().zip(resp.translations.iter()) {
            let trimmed = tr.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (pos_x, pos_y, font_size, max_width, est_height) = compute_smart_placement(
                &pending.block,
                trimmed,
                self.mon_w as i32,
                self.mon_h as i32,
                (0, 0),
            );
            obstacles.push(pending.block.rect());
            let solid_style = pending.text_style.unwrap_or(TextBlockStyle {
                bg_rgba: pending.bg_rgba.unwrap_or([14, 15, 22, 238]),
                bg_gradient: None,
                fg_rgb: Some([245, 246, 250]),
                outline_rgba: None,
                surface_rect: Some(pending.block.rect()),
                ink_rect: None,
                centered_in_surface: false,
                busy_background: false,
            });
            items.push(OverlayItem {
                bg_patch: None,
                pos_x,
                pos_y,
                font_size,
                max_width,
                est_height,
                actual_w: max_width,
                trans: trimmed.to_string(),
                src_left_mon: pending.block.left,
                src_w: pending.block.width(),
                src_top_mon: pending.block.top,
                src_bottom_mon: pending.block.bottom,
                bg_rgba: Some(solid_style.bg_rgba),
                bg_gradient: None,
                text_style: Some(solid_style),
                mask_mode: MaskMode::OpaqueFill,
            });
        }
        let _ = self
            .overlay
            .update_subtitles(&mut items, &obstacles, (0, 0));
        !items.is_empty()
    }

    pub fn shutdown(&mut self) {
        self.worker.signal_shutdown();
        self.overlay.shutdown();
    }
}

#[derive(Debug, Clone)]
pub struct PendingTranslationBlock {
    pub bg_patch: Option<Arc<BackgroundPatch>>,
    pub block: DialogueBlock,
    pub patch_sig: Option<Vec<u8>>,
    pub border_sig: Option<Vec<u8>>,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<crate::types::BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
    pub mask_mode: MaskMode,
}

#[derive(Debug, Clone)]
pub struct TranslationRequest {
    pub scene_gen: u64,
    pub context_blocks: Vec<DialogueBlock>,
    pub classified_blocks: Option<Vec<ClassifiedBlock>>,
    pub context_pack: Option<Arc<ContextPack>>,
    pub new_blocks: Vec<PendingTranslationBlock>,
    pub viewport_height: i32,
    pub source_lang: String,
    pub target_lang: String,
    pub proved_speaker_slot: bool,
}

#[derive(Debug, Clone)]
pub struct TranslationResponse {
    pub scene_gen: u64,
    pub context_blocks: Vec<DialogueBlock>,
    pub classified_blocks: Option<Vec<ClassifiedBlock>>,
    pub new_blocks: Vec<PendingTranslationBlock>,
    pub translations: Vec<String>,
    pub viewport_height: i32,
}

struct WorkerSlot {
    pending: Option<TranslationRequest>,
    shutdown: bool,
}

const TRANSLATION_WORKER_THREADS: usize = 3;

pub struct TranslationWorker {
    shared: Arc<(Mutex<WorkerSlot>, Condvar)>,
    latest_gen: Arc<AtomicU64>,
    response_rx: mpsc::Receiver<TranslationResponse>,
    handles: Vec<JoinHandle<()>>,
}

impl TranslationWorker {
    pub fn spawn(translator: Arc<TranslatorService>) -> Self {
        Self::spawn_with_fn(move |req| {
            let translations = translator.translate_contextual_blocks_with_context_and_slots(
                &req.context_blocks,
                req.classified_blocks.as_deref(),
                req.context_pack.as_deref(),
                req.viewport_height,
                &req.source_lang,
                &req.target_lang,
                req.proved_speaker_slot,
            );
            if !translations.is_empty() && !translations.iter().any(|t| t.trim().is_empty()) {
                translator.save_persistent_cache();
            }
            translations
        })
    }

    pub fn spawn_with_fn<F>(translate_fn: F) -> Self
    where
        F: Fn(&TranslationRequest) -> Vec<String> + Send + Sync + 'static,
    {
        let shared = Arc::new((
            Mutex::new(WorkerSlot {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let latest_gen = Arc::new(AtomicU64::new(0));
        let (response_tx, response_rx) = mpsc::channel();
        let translate_fn = Arc::new(translate_fn);
        let mut handles = Vec::with_capacity(TRANSLATION_WORKER_THREADS);

        for _ in 0..TRANSLATION_WORKER_THREADS {
            let thread_shared = Arc::clone(&shared);
            let thread_gen = Arc::clone(&latest_gen);
            let tx = response_tx.clone();
            let func = Arc::clone(&translate_fn);
            let handle = thread::spawn(move || loop {
                let req = {
                    let (lock, cvar) = &*thread_shared;
                    let mut slot = lock.lock().unwrap();
                    while slot.pending.is_none() && !slot.shutdown {
                        slot = cvar.wait(slot).unwrap();
                    }
                    if slot.shutdown {
                        return;
                    }
                    slot.pending.take().unwrap()
                };

                if req.scene_gen < thread_gen.load(Ordering::Acquire) {
                    continue;
                }

                let translations = func(&req);
                if req.scene_gen != thread_gen.load(Ordering::Acquire) {
                    continue;
                }

                let resp = TranslationResponse {
                    scene_gen: req.scene_gen,
                    context_blocks: req.context_blocks,
                    classified_blocks: req.classified_blocks,
                    new_blocks: req.new_blocks,
                    translations,
                    viewport_height: req.viewport_height,
                };
                if tx.send(resp).is_err() {
                    return;
                }
            });
            handles.push(handle);
        }

        Self {
            shared,
            latest_gen,
            response_rx,
            handles,
        }
    }

    pub fn submit(&self, req: TranslationRequest) {
        self.latest_gen.fetch_max(req.scene_gen, Ordering::Release);
        let (lock, cvar) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        slot.pending = Some(req);
        cvar.notify_one();
    }

    pub fn cancel_below(&self, min_gen: u64) {
        self.latest_gen.fetch_max(min_gen, Ordering::Release);
        let (lock, _) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        if let Some(ref req) = slot.pending {
            if req.scene_gen < min_gen {
                slot.pending = None;
            }
        }
    }

    pub fn try_recv_latest(&self) -> Option<TranslationResponse> {
        let mut latest = None;
        while let Ok(resp) = self.response_rx.try_recv() {
            latest = Some(resp);
        }
        latest
    }

    pub fn signal_shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        let mut slot = lock.lock().unwrap();
        slot.shutdown = true;
        slot.pending = None;
        cvar.notify_all();
    }

    pub fn shutdown_and_join(mut self) {
        self.signal_shutdown();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for TranslationWorker {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{OcrLine, Result as CoreResult};

    fn solid_frame(w: u32, h: u32, rgb_val: [u8; 3]) -> Frame {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&rgb_val);
        }
        Frame::new(w, h, rgb)
    }

    fn frame_with_dark_box(w: u32, h: u32, bg: [u8; 3], rect: Rect, fg: [u8; 3]) -> Frame {
        let mut frame = solid_frame(w, h, bg);
        for y in rect.top.max(0)..rect.bottom.min(h as i32) {
            for x in rect.left.max(0)..rect.right.min(w as i32) {
                let idx = ((y as u32 * w + x as u32) * 3) as usize;
                frame.rgb[idx..idx + 3].copy_from_slice(&fg);
            }
        }
        frame
    }

    struct FakeCapture {
        frame: Arc<Mutex<Frame>>,
        captures_overlay: bool,
        geom: (i32, i32, u32, u32),
    }

    impl ScreenCapture for FakeCapture {
        fn capture(&mut self) -> CoreResult<Frame> {
            Ok(self.frame.lock().unwrap().clone())
        }

        fn scan_geometry(&self) -> (i32, i32, u32, u32) {
            self.geom
        }

        fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
            self.geom
        }

        fn captures_own_overlay(&self) -> bool {
            self.captures_overlay
        }
    }

    struct FakeOcr {
        lines: Arc<Mutex<Vec<OcrLine>>>,
        observed_dark_pixels: Arc<Mutex<Vec<usize>>>,
    }

    impl OcrEngine for FakeOcr {
        fn read_lines(
            &self,
            frame: &Frame,
            mask_rects: &[Rect],
            _lang: &str,
            _psm: i32,
            _min_confidence: f32,
            _min_line_confidence: f32,
        ) -> CoreResult<Vec<OcrLine>> {
            let pre = crate::preprocess::preprocess_frame(frame, mask_rects);
            let dark_count = pre.pixels.iter().filter(|&&p| p < 128).count();
            self.observed_dark_pixels.lock().unwrap().push(dark_count);
            Ok(self.lines.lock().unwrap().clone())
        }
    }

    struct FakeOverlay {
        renders: Arc<Mutex<Vec<Vec<String>>>>,
        visibility_events: Arc<Mutex<Vec<bool>>>,
        mask_to_return: Rect,
    }

    impl OverlayRenderer for FakeOverlay {
        fn update_subtitles(
            &mut self,
            items: &mut [OverlayItem],
            _source_obstacles: &[Rect],
                        _scan_offset: (i32, i32),
        ) -> CoreResult<Vec<Rect>> {
            let texts: Vec<String> = items.iter().map(|i| i.trans.clone()).collect();
            self.renders.lock().unwrap().push(texts);
            if items.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![self.mask_to_return])
            }
        }

        fn set_visible(&mut self, visible: bool) -> CoreResult<()> {
            self.visibility_events.lock().unwrap().push(visible);
            Ok(())
        }
    }

    fn sample_line(text: &str) -> OcrLine {
        OcrLine {
            text: text.to_string(),
            left: 80,
            top: 220,
            width: 320,
            height: 32,
            conf: 95.0,
        }
    }

    fn sample_block(text: &str) -> DialogueBlock {
        let line = sample_line(text);
        DialogueBlock {
            lines: vec![line],
            left: 80,
            top: 220,
            right: 400,
            bottom: 252,
            combined_text: text.to_string(),
            avg_line_height: 32,
        }
    }

    fn sample_request(scene_gen: u64, text: &str) -> TranslationRequest {
        let blk = sample_block(text);
        TranslationRequest {
            scene_gen,
            context_blocks: vec![blk.clone()],
            classified_blocks: None,
            context_pack: None,
            new_blocks: vec![PendingTranslationBlock {
                bg_patch: None,
                block: blk,
                patch_sig: None,
                border_sig: None,
                bg_rgba: None,
                bg_gradient: None,
                text_style: None,
                mask_mode: MaskMode::InkPatch,
            }],
            viewport_height: 360,
            source_lang: "ja".to_string(),
            target_lang: "en".to_string(),
            proved_speaker_slot: false,
        }
    }

    #[test]
    fn drops_3000ms_delayed_translation_after_scene_clear_under_250ms() {
        let frame_rect = Rect::from_xywh(80, 220, 320, 32);
        let shared_frame = Arc::new(Mutex::new(frame_with_dark_box(
            640,
            360,
            [240, 240, 240],
            frame_rect,
            [20, 20, 20],
        )));
        let shared_lines = Arc::new(Mutex::new(vec![sample_line("今日はいい天気ですね。")]));
        let observed_dark = Arc::new(Mutex::new(Vec::new()));
        let renders = Arc::new(Mutex::new(Vec::new()));
        let visibility = Arc::new(Mutex::new(Vec::new()));

        let (slow_started_tx, slow_started_rx) = mpsc::channel();
        let (slow_done_tx, slow_done_rx) = mpsc::channel();
        let worker = TranslationWorker::spawn_with_fn(move |req| {
            let text = req.context_blocks[0].combined_text.as_str();
            if text.contains("遅い") {
                let _ = slow_started_tx.send(());
                thread::sleep(Duration::from_millis(3000));
                let _ = slow_done_tx.send(());
                vec!["STALE SLOW TRANSLATION".to_string()]
            } else {
                vec!["Nice weather today.".to_string()]
            }
        });

        let now = Instant::now();
        let mut session = LiveSession::with_worker(
            FakeCapture {
                frame: Arc::clone(&shared_frame),
                captures_overlay: false,
                geom: (0, 0, 640, 360),
            },
            FakeOcr {
                lines: Arc::clone(&shared_lines),
                observed_dark_pixels: Arc::clone(&observed_dark),
            },
            FakeOverlay {
                renders: Arc::clone(&renders),
                visibility_events: Arc::clone(&visibility),
                mask_to_return: frame_rect,
            },
            worker,
            None,
            LiveSessionConfig::new(
                "ja",
                "en",
                6,
                                Duration::from_millis(150),
            ),
            now,
        );

        session.tick(now);
        session.tick(now + Duration::from_millis(30));

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            session.tick(Instant::now());
            if renders
                .lock()
                .unwrap()
                .last()
                .map(|r| r == &vec!["Nice weather today.".to_string()])
                .unwrap_or(false)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            renders.lock().unwrap().last(),
            Some(&vec!["Nice weather today.".to_string()])
        );

        *shared_frame.lock().unwrap() =
            frame_with_dark_box(640, 360, [200, 200, 200], frame_rect, [10, 10, 10]);
        *shared_lines.lock().unwrap() = vec![sample_line("これはとても遅い翻訳です。")];

        session.tick(Instant::now());
        session.tick(Instant::now());
        slow_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("slow translation should start");

        *shared_frame.lock().unwrap() = solid_frame(640, 360, [40, 40, 40]);
        *shared_lines.lock().unwrap() = Vec::new();

        let clear_started = Instant::now();
        session.tick(Instant::now());
        let clear_elapsed = clear_started.elapsed();

        assert!(
            clear_elapsed < Duration::from_millis(250),
            "scene clear took {:?}, expected < 250ms",
            clear_elapsed
        );
        assert_eq!(
            renders.lock().unwrap().last(),
            Some(&Vec::<String>::new()),
            "overlay should clear immediately on scene change"
        );
        assert_eq!(session.state().phase, LivePhase::Idle);

        slow_done_rx
            .recv_timeout(Duration::from_secs(4))
            .expect("delayed worker reply should complete");
        thread::sleep(Duration::from_millis(30));
        session.tick(Instant::now());
        session.tick(Instant::now());

        let all_renders = renders.lock().unwrap();
        assert!(
            !all_renders
                .iter()
                .flatten()
                .any(|t| t == "STALE SLOW TRANSLATION"),
            "stale delayed translation must never render after scene clear"
        );
        session.shutdown();
    }

    #[test]
    fn skips_masking_and_peeks_when_overlay_excluded_and_runs_them_when_captured() {
        let text_rect = Rect::from_xywh(80, 220, 320, 32);

        let run_scenario = |captures_overlay: bool| -> (bool, Vec<bool>, Vec<usize>) {
            let shared_frame = Arc::new(Mutex::new(frame_with_dark_box(
                640,
                360,
                [240, 240, 240],
                text_rect,
                [10, 10, 10],
            )));
            let shared_lines = Arc::new(Mutex::new(vec![sample_line("今日はいい天気ですね。")]));
            let observed_dark = Arc::new(Mutex::new(Vec::new()));
            let renders = Arc::new(Mutex::new(Vec::new()));
            let visibility = Arc::new(Mutex::new(Vec::new()));

            let worker = TranslationWorker::spawn_with_fn(|_| vec!["Nice weather today.".into()]);

            let t0 = Instant::now();
            let mut session = LiveSession::with_worker(
                FakeCapture {
                    frame: Arc::clone(&shared_frame),
                    captures_overlay,
                    geom: (0, 0, 640, 360),
                },
                FakeOcr {
                    lines: Arc::clone(&shared_lines),
                    observed_dark_pixels: Arc::clone(&observed_dark),
                },
                FakeOverlay {
                    renders: Arc::clone(&renders),
                    visibility_events: Arc::clone(&visibility),
                    mask_to_return: text_rect,
                },
                worker,
                None,
                LiveSessionConfig::new(
                    "ja",
                    "en",
                    6,
                                        Duration::from_millis(150),
                ),
                t0,
            );

            let has_guard = session.has_self_capture_guard();
            session.tick(t0);
            session.tick(t0 + Duration::from_millis(30));

            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                session.tick(t0 + Duration::from_millis(60));
                if !renders.lock().unwrap().is_empty() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                renders.lock().unwrap().last(),
                Some(&vec!["Nice weather today.".to_string()])
            );

            observed_dark.lock().unwrap().clear();

            *shared_frame.lock().unwrap() =
                frame_with_dark_box(640, 360, [180, 180, 180], text_rect, [10, 10, 10]);

            session.tick(t0 + Duration::from_millis(1000));
            let vis = visibility.lock().unwrap().clone();
            let dark = observed_dark.lock().unwrap().clone();
            session.shutdown();
            (has_guard, vis, dark)
        };

        let (excluded_guard, excluded_vis, excluded_dark) = run_scenario(false);
        assert!(!excluded_guard);
        assert!(
            excluded_vis.is_empty(),
            "overlay-excluding backend must never hide overlay to peek"
        );
        assert!(
            excluded_dark.iter().all(|&count| count > 0),
            "overlay-excluding backend must never mask out source pixels before OCR"
        );

        let (captured_guard, captured_vis, _captured_dark) = run_scenario(true);
        assert!(captured_guard);
        assert!(
            captured_vis.contains(&false) && captured_vis.contains(&true),
            "self-capturing backend must hide and restore overlay during inplace peek"
        );
    }

    #[test]
    fn pause_resume_and_style_switch_clear_state_and_toggle_overlay() {
        let text_rect = Rect::from_xywh(80, 220, 320, 32);
        let shared_frame = Arc::new(Mutex::new(frame_with_dark_box(
            640,
            360,
            [240, 240, 240],
            text_rect,
            [10, 10, 10],
        )));
        let shared_lines = Arc::new(Mutex::new(vec![sample_line("今日はいい天気ですね。")]));
        let observed_dark = Arc::new(Mutex::new(Vec::new()));
        let renders = Arc::new(Mutex::new(Vec::new()));
        let visibility = Arc::new(Mutex::new(Vec::new()));
        let worker = TranslationWorker::spawn_with_fn(|_| vec!["Nice weather today.".into()]);

        let t0 = Instant::now();
        let mut session = LiveSession::with_worker(
            FakeCapture {
                frame: Arc::clone(&shared_frame),
                captures_overlay: false,
                geom: (0, 0, 640, 360),
            },
            FakeOcr {
                lines: Arc::clone(&shared_lines),
                observed_dark_pixels: Arc::clone(&observed_dark),
            },
            FakeOverlay {
                renders: Arc::clone(&renders),
                visibility_events: Arc::clone(&visibility),
                mask_to_return: text_rect,
            },
            worker,
            None,
            LiveSessionConfig::new(
                "ja",
                "en",
                6,
                                Duration::from_millis(150),
            ),
            t0,
        );

        assert!(session.set_paused(true));
        assert!(!session.set_paused(true));
        assert_eq!(session.state().phase, LivePhase::Paused);
        assert_eq!(session.tick(t0), Duration::from_millis(100));
        assert_eq!(*visibility.lock().unwrap(), vec![false]);

        assert!(session.set_paused(false));
        assert_eq!(session.state().phase, LivePhase::Idle);
        assert_eq!(*visibility.lock().unwrap(), vec![false, true]);

                                session.shutdown();
    }

    #[test]
    fn drops_stale_generation_translation_after_scene_clear() {
        let now = Instant::now();
        let mut state = LiveLoopState::new();
        let gen1 = state.begin_translation("line-1".to_string()).unwrap();
        assert_eq!(gen1, 1);
        assert_eq!(state.phase, LivePhase::Translating { scene_gen: 1 });

        state.on_scene_cleared();
        assert_eq!(state.scene_gen, 2);
        assert_eq!(state.phase, LivePhase::Idle);
        assert!(state.in_flight_key.is_none());
        assert!(!state.accept_translation(gen1, false, true, now));

        let worker = TranslationWorker::spawn_with_fn(|req| {
            thread::sleep(Duration::from_millis(60));
            vec![format!("tx:{}", req.context_blocks[0].combined_text)]
        });
        worker.submit(sample_request(gen1, "おはよう"));
        thread::sleep(Duration::from_millis(15));
        worker.cancel_below(state.scene_gen);
        thread::sleep(Duration::from_millis(80));
        assert!(worker.try_recv_latest().is_none());
        worker.shutdown_and_join();
    }

    #[test]
    fn transitions_live_loop_state_without_stuck_flags() {
        let now = Instant::now();
        let mut state = LiveLoopState::new();
        assert_eq!(state.phase, LivePhase::Idle);

        state.update_after_reconcile(true, false, false);
        assert_eq!(state.phase, LivePhase::Stabilizing);
        assert!(state.must_scan(now));

        let gen = state.begin_translation("sig-a".to_string()).unwrap();
        assert!(state.begin_translation("sig-a".to_string()).is_none());
        state.update_after_reconcile(false, false, false);
        assert_eq!(state.phase, LivePhase::Translating { scene_gen: gen });
        assert_eq!(
            state.next_poll_delay(Duration::from_millis(150)),
            Duration::from_millis(8)
        );

        assert!(state.accept_translation(gen, false, true, now));
        assert_eq!(state.phase, LivePhase::Displaying);
        assert!(state.in_flight_key.is_none());
        assert!(state.next_retry_at.is_none());

        assert!(state.pause());
        assert!(state.is_paused());
        assert!(!state.pause());
        assert!(state.resume());
        assert_eq!(state.phase, LivePhase::Idle);

                        assert!(!state.pending_scan);
        assert!(!state.needs_followup_scan);
        assert!(state.next_retry_at.is_none());
        assert!(state.in_flight_key.is_none());
    }

    #[test]
    fn worker_latest_wins_skips_superseded_requests() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);

        let worker = TranslationWorker::spawn_with_fn(move |req| {
            if req.scene_gen == 1 {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            vec![format!("gen-{}", req.scene_gen)]
        });

        worker.submit(sample_request(1, "first"));
        started_rx.recv().unwrap();

        worker.submit(sample_request(2, "second"));
        worker.submit(sample_request(3, "third"));
        release_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut received = Vec::new();
        while Instant::now() < deadline {
            if let Some(resp) = worker.try_recv_latest() {
                received.push(resp);
                if received.last().map(|r| r.scene_gen) == Some(3) {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert!(!received.is_empty());
        assert!(!received.iter().any(|r| r.scene_gen == 2));
        let last = received.last().unwrap();
        assert_eq!(last.scene_gen, 3);
        assert_eq!(last.translations, vec!["gen-3"]);
        worker.shutdown_and_join();
    }

    #[test]
    fn overlay_excluded_choice_polarity_flip_mid_translation_does_not_drop_choice() {
        // Reproduces Persona 4 choice screen on overlay-excluded capture (e.g. PipeWire Portal):
        // Choice 1 flips from white-pill to dark-bg while translation is in flight.
        // Without border polarity detection on overlay-excluded frames + sticky followup,
        // Choice 1 is rejected as stale and can be left untranslated while Choice 2 renders.
        let choice1_rect = Rect::from_xywh(120, 140, 380, 50);
        let choice2_rect = Rect::from_xywh(120, 224, 340, 50);
        let prompt_rect = Rect::from_xywh(140, 420, 680, 50);

        let make_frame = |first_selected: bool| {
            let mut f = solid_frame(1000, 560, [28, 24, 20]);
            let fill = |frame: &mut Frame, r: Rect, color: [u8; 3]| {
                for y in r.top.max(0)..r.bottom.min(frame.height as i32) {
                    for x in r.left.max(0)..r.right.min(frame.width as i32) {
                        let idx = (y as usize * frame.width as usize + x as usize) * 3;
                        frame.rgb[idx..idx + 3].copy_from_slice(&color);
                    }
                }
            };
            let (c1_bg, c1_fg, c2_bg, c2_fg) = if first_selected {
                ([246, 246, 244], [45, 30, 20], [28, 24, 20], [244, 244, 244])
            } else {
                ([28, 24, 20], [244, 244, 244], [246, 246, 244], [45, 30, 20])
            };
            // Choice 1 box + glyphs
            fill(&mut f, Rect::from_xywh(80, 128, 520, 74), c1_bg);
            fill(&mut f, Rect::from_xywh(140, 152, 300, 24), c1_fg);
            // Choice 2 box + glyphs
            fill(&mut f, Rect::from_xywh(80, 212, 520, 74), c2_bg);
            fill(&mut f, Rect::from_xywh(140, 236, 260, 24), c2_fg);
            // Prompt box + glyphs
            fill(&mut f, Rect::from_xywh(60, 396, 860, 110), [114, 98, 68]);
            fill(&mut f, Rect::from_xywh(160, 434, 580, 24), [235, 230, 218]);
            f
        };

        let frame = Arc::new(Mutex::new(make_frame(true)));
        let lines = Arc::new(Mutex::new(vec![
            OcrLine {
                text: "部屋で見てみる".into(),
                left: choice1_rect.left,
                top: choice1_rect.top,
                width: choice1_rect.width(),
                height: choice1_rect.height(),
                conf: 95.0,
            },
            OcrLine {
                text: "まだ戻らない".into(),
                left: choice2_rect.left,
                top: choice2_rect.top,
                width: choice2_rect.width(),
                height: choice2_rect.height(),
                conf: 95.0,
            },
            OcrLine {
                text: "マヨナカテレビを見てみようか".into(),
                left: prompt_rect.left,
                top: prompt_rect.top,
                width: prompt_rect.width(),
                height: prompt_rect.height(),
                conf: 95.0,
            },
        ]));

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let worker = TranslationWorker::spawn_with_fn(move |req| {
            if req.scene_gen == 1 {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            req.context_blocks
                .iter()
                .map(|b| format!("EN:{}", b.combined_text))
                .collect()
        });

        let renders = Arc::new(Mutex::new(Vec::new()));
        let vis = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let cfg = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(50))
            .with_smart_vn_pipeline(2);
        let mut session = LiveSession::with_worker(
            FakeCapture {
                frame: Arc::clone(&frame),
                captures_overlay: false,
                geom: (0, 0, 1000, 560),
            },
            FakeOcr {
                lines: Arc::clone(&lines),
                observed_dark_pixels: Arc::new(Mutex::new(Vec::new())),
            },
            FakeOverlay {
                renders: Arc::clone(&renders),
                visibility_events: Arc::clone(&vis),
                mask_to_return: Rect::from_xywh(0, 0, 10, 10),
            },
            worker,
            None,
            cfg,
            t0,
        );

        let mut now = t0;
        // Tick 1 dispatches translation (scene_gen = 1)
        session.tick(now);
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        // User presses DOWN while translation is in flight: choice 1 flips white->dark, choice 2 flips dark->white!
        *frame.lock().unwrap() = make_frame(false);
        release_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(20));

        // Next tick receives the translation on the flipped frame!
        now += Duration::from_millis(50);
        session.tick(now);

        let rendered_immediately = renders.lock().unwrap().last().cloned().unwrap_or_default();
        assert_eq!(
            rendered_immediately.len(),
            3,
            "all 3 blocks must render immediately on polarity flip without dropping choices; got {:?}",
            rendered_immediately
        );
        assert!(
            rendered_immediately.iter().any(|s| s.contains("部屋で見てみる")),
            "top choice must not be dropped on polarity flip; got {:?}",
            rendered_immediately
        );
        session.shutdown();
    }

    struct DynamicCapture {
        frame: Arc<Mutex<Frame>>,
        scan: Arc<Mutex<(i32, i32, u32, u32)>>,
        mon: Arc<Mutex<(i32, i32, u32, u32)>>,
    }

    impl ScreenCapture for DynamicCapture {
        fn capture(&mut self) -> CoreResult<Frame> {
            Ok(self.frame.lock().unwrap().clone())
        }

        fn scan_geometry(&self) -> (i32, i32, u32, u32) {
            *self.scan.lock().unwrap()
        }

        fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
            *self.mon.lock().unwrap()
        }

        fn captures_own_overlay(&self) -> bool {
            false
        }
    }

    struct CapturingOverlay {
        items_log: Arc<Mutex<Vec<Vec<OverlayItem>>>>,
    }

    impl OverlayRenderer for CapturingOverlay {
        fn update_subtitles(
            &mut self,
            items: &mut [OverlayItem],
            _source_obstacles: &[Rect],
            _scan_offset: (i32, i32),
        ) -> CoreResult<Vec<Rect>> {
            self.items_log.lock().unwrap().push(items.to_vec());
            Ok(Vec::new())
        }

        fn set_visible(&mut self, _visible: bool) -> CoreResult<()> {
            Ok(())
        }
    }

    #[test]
    fn tracks_dynamic_window_move_and_resize_in_live_session() {
        let frame = Arc::new(Mutex::new(frame_with_dark_box(
            1356,
            836,
            [20, 20, 24],
            Rect::from_xywh(100, 500, 420, 40),
            [240, 240, 240],
        )));
        let scan = Arc::new(Mutex::new((282, 142, 1356, 836)));
        let mon = Arc::new(Mutex::new((0, 0, 1920, 1080)));
        let block_line = OcrLine {
            text: "今日は雨だ。".into(),
            left: 100,
            top: 500,
            width: 420,
            height: 40,
            conf: 96.0,
        };
        let lines = Arc::new(Mutex::new(vec![block_line]));
        let items_log = Arc::new(Mutex::new(Vec::new()));
        let worker = TranslationWorker::spawn_with_fn(|req| {
            req.context_blocks
                .iter()
                .map(|_| "It's raining today.".to_string())
                .collect()
        });
        let t0 = Instant::now();
        let cfg = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(50))
            .with_smart_vn_pipeline(1);
        let mut session = LiveSession::with_worker(
            DynamicCapture {
                frame: Arc::clone(&frame),
                scan: Arc::clone(&scan),
                mon: Arc::clone(&mon),
            },
            FakeOcr {
                lines: Arc::clone(&lines),
                observed_dark_pixels: Arc::new(Mutex::new(Vec::new())),
            },
            CapturingOverlay {
                items_log: Arc::clone(&items_log),
            },
            worker,
            None,
            cfg,
            t0,
        );

        let mut now = t0;
        session.tick(now);
        thread::sleep(Duration::from_millis(60));
        now += Duration::from_millis(50);
        session.tick(now);

        let first = items_log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("expected initial render");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].src_left_mon, 282 + 100);
        assert_eq!(first[0].src_top_mon, 142 + 500);
        let first_pos_x = first[0].pos_x;
        let first_pos_y = first[0].pos_y;
        assert!((first_pos_x - (282 + 100)).abs() <= 10);
        assert!((first_pos_y - (142 + 500)).abs() <= 10);

        *scan.lock().unwrap() = (500, 200, 1356, 836);
        now += Duration::from_millis(50);
        session.tick(now);

        let moved = items_log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("expected render after move");
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].src_left_mon, 500 + 100);
        assert_eq!(moved[0].src_top_mon, 200 + 500);
        assert_eq!(moved[0].pos_x - first_pos_x, 218);
        assert_eq!(moved[0].pos_y - first_pos_y, 58);

        *frame.lock().unwrap() = solid_frame(1920, 1080, [20, 20, 24]);
        *lines.lock().unwrap() = Vec::new();
        *scan.lock().unwrap() = (0, 0, 1920, 1080);
        now += Duration::from_millis(50);
        session.tick(now);

        let cleared = items_log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("expected overlay clear after resize");
        assert!(
            cleared.is_empty(),
            "stale windowed subtitle must clear on resize, got {:?}",
            cleared
        );

        session.shutdown();
    }

    fn paint_rect(frame: &mut Frame, rect: Rect, rgb: [u8; 3]) {
        let x0 = rect.left.max(0).min(frame.width as i32);
        let y0 = rect.top.max(0).min(frame.height as i32);
        let x1 = rect.right.max(0).min(frame.width as i32);
        let y1 = rect.bottom.max(0).min(frame.height as i32);
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = ((y as u32 * frame.width + x as u32) * 3) as usize;
                frame.rgb[idx..idx + 3].copy_from_slice(&rgb);
            }
        }
    }

    #[test]
    fn stale_inkpatch_translation_rejected_on_resize_even_when_background_polarity_flips() {
        let win_speaker = Rect::from_xywh(418, 769, 160, 28);
        let win_body = Rect::from_xywh(418, 827, 480, 32);
        let full_speaker = Rect::from_xywh(192, 810, 210, 38);
        let full_body = Rect::from_xywh(192, 886, 680, 44);

        let mut f1 = solid_frame(1920, 1080, [18, 18, 22]);
        paint_rect(&mut f1, Rect::from_xywh(380, 740, 1100, 220), [95, 78, 52]);
        paint_rect(&mut f1, win_speaker, [245, 245, 245]);
        paint_rect(&mut f1, win_body, [245, 245, 245]);

        let mut f2 = solid_frame(1920, 1080, [18, 18, 22]);
        paint_rect(&mut f2, Rect::from_xywh(80, 730, 1760, 68), [255, 245, 36]);
        paint_rect(&mut f2, Rect::from_xywh(80, 798, 1760, 76), [255, 160, 20]);
        paint_rect(&mut f2, Rect::from_xywh(80, 874, 1760, 170), [95, 78, 52]);
        paint_rect(
            &mut f2,
            Rect::from_xywh(win_speaker.left + 12, win_speaker.top + 8, 48, 12),
            [24, 24, 24],
        );
        paint_rect(&mut f2, full_speaker, [30, 30, 30]);
        paint_rect(&mut f2, full_body, [250, 250, 250]);
        assert!(sample_background_patch(&f2, win_speaker).is_some());

        let frame = Arc::new(Mutex::new(f1));
        let lines = Arc::new(Mutex::new(vec![
            OcrLine {
                text: "花村陽介".into(),
                left: win_speaker.left,
                top: win_speaker.top,
                width: win_speaker.width(),
                height: win_speaker.height(),
                conf: 96.0,
            },
            OcrLine {
                text: "天城だよな！顔本人だったし".into(),
                left: win_body.left,
                top: win_body.top,
                width: win_body.width(),
                height: win_body.height(),
                conf: 96.0,
            },
        ]));

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let worker = TranslationWorker::spawn_with_fn(move |req| {
            if req.scene_gen == 1 {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            req.context_blocks
                .iter()
                .map(|b| {
                    if b.combined_text.contains("花村") {
                        "Yosuke Hanamura".to_string()
                    } else {
                        "It's Amagi, right! That was her face.".to_string()
                    }
                })
                .collect()
        });

        let items_log = Arc::new(Mutex::new(Vec::new()));
        let t0 = Instant::now();
        let cfg = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(50))
            .with_smart_vn_pipeline(1);
        let mut session = LiveSession::with_worker(
            FakeCapture {
                frame: Arc::clone(&frame),
                captures_overlay: false,
                geom: (0, 0, 1920, 1080),
            },
            FakeOcr {
                lines: Arc::clone(&lines),
                observed_dark_pixels: Arc::new(Mutex::new(Vec::new())),
            },
            CapturingOverlay {
                items_log: Arc::clone(&items_log),
            },
            worker,
            None,
            cfg,
            t0,
        );

        let mut now = t0;
        session.tick(now);
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        *frame.lock().unwrap() = f2;
        *lines.lock().unwrap() = vec![
            OcrLine {
                text: "花村陽介".into(),
                left: full_speaker.left,
                top: full_speaker.top,
                width: full_speaker.width(),
                height: full_speaker.height(),
                conf: 96.0,
            },
            OcrLine {
                text: "天城だよな！顔本人だったし".into(),
                left: full_body.left,
                top: full_body.top,
                width: full_body.width(),
                height: full_body.height(),
                conf: 96.0,
            },
        ];
        release_tx.send(()).unwrap();
        thread::sleep(Duration::from_millis(25));

        now += Duration::from_millis(50);
        session.tick(now);

        let after_release = items_log.lock().unwrap().last().cloned().unwrap_or_default();
        assert!(
            !after_release
                .iter()
                .any(|i| i.src_top_mon == win_speaker.top || i.src_top_mon == win_body.top),
            "stale windowed InkPatch translation must be rejected when patch changes with polarity flip, got {:?}",
            after_release
                .iter()
                .map(|i| (i.src_left_mon, i.src_top_mon, i.trans.as_str()))
                .collect::<Vec<_>>()
        );

        for _ in 0..4 {
            now += Duration::from_millis(50);
            session.tick(now);
            thread::sleep(Duration::from_millis(25));
        }

        let final_items = items_log
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("expected fullscreen render");
        assert_eq!(
            final_items.len(),
            2,
            "expected only 2 fullscreen items, got {:?}",
            final_items
                .iter()
                .map(|i| (i.src_left_mon, i.src_top_mon, i.trans.as_str()))
                .collect::<Vec<_>>()
        );
        assert!(final_items.iter().any(|i| i.src_top_mon == full_speaker.top));
        assert!(final_items.iter().any(|i| i.src_top_mon == full_body.top));

        session.shutdown();
    }

    fn test_sticky(text: &str, rect: Rect) -> StickySubtitle {
        StickySubtitle {
            bg_patch: None,
            source_text: text.to_string(),
            trans: format!("TR:{text}"),
            src_rect: rect,
            pos_x: rect.left,
            pos_y: rect.top,
            font_size: 22,
            max_width: rect.width(),
            est_height: rect.height(),
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: MaskMode::InkPatch,
            miss_count: 0,
        }
    }

    fn intrusion_block(text: &str, left: i32, top: i32, right: i32, bottom: i32) -> DialogueBlock {
        DialogueBlock {
            lines: Vec::new(),
            left,
            top,
            right,
            bottom,
            combined_text: text.to_string(),
            avg_line_height: bottom - top,
        }
    }

    #[test]
    fn same_content_commit_preserves_backoff_and_intrusion_state() {
        let t0 = Instant::now();
        let mut guard = SelfCaptureGuard::new(t0);
        let sticky = test_sticky(
            "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…",
            Rect::from_xywh(300, 230, 600, 50),
        );
        let sibling = intrusion_block("別の選択肢", 120, 230, 290, 280);
        assert!(guard.should_peek_for_intrusion(&[sticky.clone()], &[sibling], t0));
        let remembered = guard.last_intrusion_sig.clone();
        assert!(!remembered.is_empty());

        guard.inplace_peek_backoff_secs = 3.0;
        guard.next_inplace_peek_at = t0 + Duration::from_secs(3);
        guard.record_render_committed(true, true, false, t0 + Duration::from_secs(1));
        assert_eq!(
            guard.inplace_peek_backoff_secs, 3.0,
            "same-content redraw must not reset inplace peek backoff"
        );
        assert_eq!(
            guard.last_intrusion_sig, remembered,
            "same-content redraw must not forget an already-handled intrusion hit"
        );
        assert_eq!(
            guard.next_inplace_peek_at,
            t0 + Duration::from_secs(3),
            "same-content redraw must not move the backoff deadline earlier"
        );

        guard.record_render_committed(
            true,
            false,
            true,
            t0 + Duration::from_secs(4),
        );
        assert_eq!(
            guard.inplace_peek_backoff_secs, 0.0,
            "real content change resets the backoff window"
        );
        assert!(guard.last_intrusion_sig.is_empty());
        assert_eq!(
            guard.next_inplace_peek_at,
            t0 + Duration::from_secs(4) + Duration::from_millis(500)
        );
    }

    #[test]
    fn persistent_intrusion_does_not_retrigger_after_backoff_and_tolerates_jitter() {
        let t0 = Instant::now();
        let mut guard = SelfCaptureGuard::new(t0);
        let sticky = test_sticky(
            "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…",
            Rect::from_xywh(300, 230, 600, 50),
        );
        let hit = intrusion_block("別の選択肢", 120, 230, 290, 280);
        assert!(guard.should_peek_for_intrusion(&[sticky.clone()], std::slice::from_ref(&hit), t0));
        guard.record_peek_backoff(t0);

        let jittered = intrusion_block("別の 選択肢", 124, 232, 294, 282);
        assert!(
            !guard.should_peek_for_intrusion(
                &[sticky.clone()],
                &[jittered],
                t0 + Duration::from_secs(5)
            ),
            "same persistent nearby hit with jittered coords/whitespace must not re-trigger after backoff"
        );

        let new_hit = intrusion_block("雪子に", 100, 230, 290, 280);
        assert!(
            guard.should_peek_for_intrusion(
                &[sticky],
                &[new_hit],
                t0 + Duration::from_secs(5)
            ),
            "a genuinely new adjacent fragment still triggers an intrusion peek"
        );
    }

    #[test]
    fn intrusion_signature_ignores_sticky_fragments_and_above_row_nameplates() {
        let sticky = test_sticky(
            "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…",
            Rect::from_xywh(300, 230, 600, 50),
        );
        let edge_fragment = intrusion_block("対シャドウ兵器と", 110, 230, 290, 280);
        let nameplate_above = intrusion_block("真田 明彦", 300, 190, 470, 222);
        let genuine = intrusion_block("雪子に", 100, 230, 290, 280);
        let sig = intrusion_signature(
            &[sticky.clone()],
            &[
                edge_fragment.clone(),
                nameplate_above.clone(),
                genuine.clone(),
            ],
            &[],
        );
        assert_eq!(
            sig, "雪子に",
            "sticky-text edge fragments and speaker rows above dialogue must not count as intrusion hits"
        );

        // The same nearby text with jittered coordinates/whitespace yields the same signature.
        let a = intrusion_block("真田 明彦", 680, 232, 850, 282);
        let b = intrusion_block("真田明彦", 686, 234, 856, 284);
        assert_eq!(
            intrusion_signature(&[sticky.clone()], &[a], &[]),
            intrusion_signature(&[sticky], &[b], &[]),
        );
    }
}
