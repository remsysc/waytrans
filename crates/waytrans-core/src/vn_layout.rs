use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::types::{DialogueBlock, OcrLine, Rect};

pub const LAYOUT_SCHEMA_VERSION: u32 = 1;
const SLOT_PROMOTION_OBSERVATIONS: u32 = 3;
const SLOT_DRIFT_TOLERANCE: f32 = 0.04;
const SLOT_MARGIN_NORM: f32 = 0.015;
const SLOT_DECAY_MISSES: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl NormRect {
    pub fn from_rect(rect: Rect, scan_w: i32, scan_h: i32) -> Self {
        let sw = scan_w.max(1) as f32;
        let sh = scan_h.max(1) as f32;
        let x = (rect.left as f32 / sw).clamp(0.0, 1.0);
        let y = (rect.top as f32 / sh).clamp(0.0, 1.0);
        let right = (rect.right as f32 / sw).clamp(x, 1.0);
        let bottom = (rect.bottom as f32 / sh).clamp(y, 1.0);
        Self {
            x,
            y,
            w: (right - x).max(0.001),
            h: (bottom - y).max(0.001),
        }
    }

    pub fn to_pixels(self, scan_w: i32, scan_h: i32) -> Rect {
        let sw = scan_w.max(1) as f32;
        let sh = scan_h.max(1) as f32;
        let left = (self.x * sw).round() as i32;
        let top = (self.y * sh).round() as i32;
        let right = ((self.x + self.w) * sw).round().max((left + 1) as f32) as i32;
        let bottom = ((self.y + self.h) * sh).round().max((top + 1) as f32) as i32;
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    pub fn expanded(self, margin: f32) -> Self {
        let x = (self.x - margin).max(0.0);
        let y = (self.y - margin).max(0.0);
        let right = (self.right() + margin).min(1.0);
        let bottom = (self.bottom() + margin).min(1.0);
        Self {
            x,
            y,
            w: (right - x).max(0.001),
            h: (bottom - y).max(0.001),
        }
    }

    pub fn contains_point(self, cx: f32, cy: f32) -> bool {
        cx >= self.x && cx <= self.right() && cy >= self.y && cy <= self.bottom()
    }

    pub fn iou(self, other: Self) -> f32 {
        let ix0 = self.x.max(other.x);
        let iy0 = self.y.max(other.y);
        let ix1 = self.right().min(other.right());
        let iy1 = self.bottom().min(other.bottom());
        let iw = (ix1 - ix0).max(0.0);
        let ih = (iy1 - iy0).max(0.0);
        let inter = iw * ih;
        if inter <= 0.0 {
            return 0.0;
        }
        let union = self.w * self.h + other.w * other.h - inter;
        if union <= 0.0 {
            0.0
        } else {
            inter / union
        }
    }

    fn matches_band(self, obs: Self, tol: f32) -> bool {
        let (ocx, ocy) = obs.center();
        if !self.expanded(tol).contains_point(ocx, ocy) {
            return false;
        }
        if self.iou(obs) >= 0.40 {
            return true;
        }
        let (scx, scy) = self.center();
        let edge_close = (obs.x - self.x).abs() <= tol && (obs.y - self.y).abs() <= tol;
        let center_close = (ocx - scx).abs() <= tol && (ocy - scy).abs() <= tol;
        edge_close || center_close
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotStatus {
    Candidate,
    Proved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutSlot {
    pub rect: NormRect,
    pub baseline_line_h_norm: f32,
    pub dark_background: Option<bool>,
    pub observations: u32,
    pub consecutive_misses: u32,
    pub status: SlotStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VnLayoutProfile {
    pub schema_version: u32,
    pub profile_key: String,
    pub dialogue_slot: Option<LayoutSlot>,
    pub speaker_slot: Option<LayoutSlot>,
    pub choice_region: Option<LayoutSlot>,
}

impl VnLayoutProfile {
    pub fn empty(profile_key: impl Into<String>) -> Self {
        Self {
            schema_version: LAYOUT_SCHEMA_VERSION,
            profile_key: profile_key.into(),
            dialogue_slot: None,
            speaker_slot: None,
            choice_region: None,
        }
    }

    pub fn sanitize_key(raw: &str) -> String {
        let sanitized: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed = sanitized.trim_matches('_');
        if trimmed.is_empty() {
            "default".to_string()
        } else {
            trimmed.to_string()
        }
    }

    pub fn default_path(profile_key: &str) -> PathBuf {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join("waytrans")
            .join("layouts")
            .join(format!("{}.json", Self::sanitize_key(profile_key)))
    }

    pub fn save_to_path(&self, path: &Path) -> std::result::Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create layout cache dir {:?}: {e}", parent))?;
        }
        let mut payload = self.clone();
        payload.schema_version = LAYOUT_SCHEMA_VERSION;
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serialize layout profile: {e}"))?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("layout.json");
        let tmp = path.with_file_name(format!("{file_name}.tmp.{}", std::process::id()));
        std::fs::write(&tmp, json).map_err(|e| format!("write layout temp {:?}: {e}", tmp))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("rename layout cache {:?}: {e}", path))
    }

    pub fn load_from_path(path: &Path) -> std::result::Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("read layout cache {:?}: {e}", path))?;
        let profile: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("parse layout cache {:?}: {e}", path))?;
        if profile.schema_version != LAYOUT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported layout schema_version {} (expected {}) in {:?}",
                profile.schema_version, LAYOUT_SCHEMA_VERSION, path
            ));
        }
        Ok(profile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockRole {
    Speaker,
    Dialogue,
    Prompt,
    Choice,
}

impl BlockRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Speaker => "speaker",
            Self::Dialogue => "dialogue",
            Self::Prompt => "prompt",
            Self::Choice => "choice",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClassifiedBlock {
    pub block: DialogueBlock,
    pub role: BlockRole,
    pub speaker: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VnSceneArchetype {
    Empty,
    AdvDialogue {
        speaker: Option<DialogueBlock>,
        body: DialogueBlock,
        extra_blocks: Vec<DialogueBlock>,
        anchor_rect: Rect,
    },
    ChoiceMenu {
        choices: Vec<DialogueBlock>,
        prompt: Option<DialogueBlock>,
        extra_blocks: Vec<DialogueBlock>,
    },
    NvlPage {
        pinned_blocks: Vec<DialogueBlock>,
        new_blocks: Vec<DialogueBlock>,
    },
}

impl VnSceneArchetype {
    pub fn into_classified_blocks(self) -> Vec<ClassifiedBlock> {
        match self {
            VnSceneArchetype::Empty => Vec::new(),
            VnSceneArchetype::AdvDialogue {
                speaker,
                mut body,
                extra_blocks,
                anchor_rect,
            } => {
                body.left = anchor_rect.left;
                body.top = anchor_rect.top;
                body.right = anchor_rect.right;
                body.bottom = anchor_rect.bottom;
                let mut out = Vec::with_capacity(2 + extra_blocks.len());
                let speaker_name = speaker.as_ref().map(|sp| sp.combined_text.trim().to_string());
                if let Some(sp) = speaker {
                    out.push(ClassifiedBlock {
                        block: sp,
                        role: BlockRole::Speaker,
                        speaker: None,
                    });
                }
                out.push(ClassifiedBlock {
                    block: body,
                    role: BlockRole::Dialogue,
                    speaker: speaker_name,
                });
                for extra in extra_blocks {
                    out.push(ClassifiedBlock {
                        block: extra,
                        role: BlockRole::Dialogue,
                        speaker: None,
                    });
                }
                out
            }
            VnSceneArchetype::ChoiceMenu {
                choices,
                prompt,
                extra_blocks,
            } => {
                let mut out = Vec::with_capacity(choices.len() + usize::from(prompt.is_some()) + extra_blocks.len());
                for ch in choices {
                    out.push(ClassifiedBlock {
                        block: ch,
                        role: BlockRole::Choice,
                        speaker: None,
                    });
                }
                if let Some(p) = prompt {
                    out.push(ClassifiedBlock {
                        block: p,
                        role: BlockRole::Prompt,
                        speaker: None,
                    });
                }
                for extra in extra_blocks {
                    out.push(ClassifiedBlock {
                        block: extra,
                        role: BlockRole::Dialogue,
                        speaker: None,
                    });
                }
                out
            }
            VnSceneArchetype::NvlPage {
                pinned_blocks,
                new_blocks,
            } => {
                let mut out = Vec::with_capacity(pinned_blocks.len() + new_blocks.len());
                for b in pinned_blocks.into_iter().chain(new_blocks) {
                    out.push(ClassifiedBlock {
                        block: b,
                        role: BlockRole::Dialogue,
                        speaker: None,
                    });
                }
                out
            }
        }
    }
}

pub fn strip_decorative_vn_brackets(s: &str) -> &str {
    let mut t = s.trim();
    for (open, close) in [('【', '】'), ('『', '』'), ('「', '」'), ('[', ']')] {
        if t.starts_with(open) && t.ends_with(close) {
            let inner = &t[open.len_utf8()..t.len() - close.len_utf8()];
            if !inner.trim().is_empty() {
                t = inner.trim();
            }
        }
    }
    t
}

pub fn is_speaker_nameplate_text(text: &str) -> bool {
    let stripped = strip_decorative_vn_brackets(text);
    let char_len = stripped.chars().count();
    if stripped.is_empty() || stripped.contains('\n') || char_len > 16 {
        return false;
    }
    let is_mystery_speaker = stripped.chars().all(|c| matches!(c, '？' | '?'));
    if !is_mystery_speaker
        && (stripped.contains('、')
            || stripped.contains('，')
            || stripped
                .chars()
                .last()
                .map(|c| matches!(c, '。' | '！' | '？' | '!' | '?' | '…'))
                .unwrap_or(false))
    {
        return false;
    }
    true
}

pub fn is_speaker_above_body(speaker: &DialogueBlock, body: &DialogueBlock) -> bool {
    let sp_text = speaker.combined_text.trim();
    if !is_speaker_nameplate_text(sp_text) {
        return false;
    }
    let char_len = strip_decorative_vn_brackets(sp_text).chars().count();
    let max_vert_gap = ((speaker.height() as f64 * 2.5) as i32).max(110);
    let gap = body.top - speaker.bottom;
    let speaker_narrow = (speaker.width() as f64) < (body.width() as f64) * 0.55;
    let aligned = (body.left - speaker.left).abs() <= 120
        || (speaker.right > body.left && speaker.left < body.right);
    body.top > speaker.top
        && (-16..=max_vert_gap).contains(&gap)
        && aligned
        && speaker_narrow
        && (body.combined_text.trim().chars().count() > char_len
            || (body.width() as f64) > (speaker.width() as f64) * 1.3)
}

pub fn is_speaker_nameplate(block: &DialogueBlock, bodies: &[DialogueBlock]) -> bool {
    bodies.iter().any(|body| is_speaker_above_body(block, body))
}

pub fn classify_block_roles(blocks: &[DialogueBlock], viewport_height: i32) -> Vec<ClassifiedBlock> {
    if blocks.is_empty() {
        return Vec::new();
    }
    let bottom_threshold = if viewport_height > 200 {
        (viewport_height as f64 * 0.64) as i32
    } else {
        650
    };

    let mut out: Vec<ClassifiedBlock> = blocks
        .iter()
        .map(|b| ClassifiedBlock {
            block: b.clone(),
            role: BlockRole::Dialogue,
            speaker: None,
        })
        .collect();

    let mut speaker_indices = Vec::new();
    for i in 0..blocks.len() {
        if !is_speaker_nameplate_text(&blocks[i].combined_text) {
            continue;
        }
        let mut child_indices = Vec::new();
        for j in 0..blocks.len() {
            if i == j {
                continue;
            }
            if is_speaker_above_body(&blocks[i], &blocks[j]) {
                child_indices.push(j);
            }
        }
        if !child_indices.is_empty() {
            out[i].role = BlockRole::Speaker;
            speaker_indices.push(i);
            let sp = blocks[i].combined_text.trim().to_string();
            for j in child_indices {
                if out[j].speaker.is_none() {
                    out[j].speaker = Some(sp.clone());
                }
            }
        }
    }

    let mut prompt_count = 0usize;
    let mut choice_count = 0usize;
    for (i, b) in blocks.iter().enumerate() {
        if speaker_indices.contains(&i) {
            continue;
        }
        if b.top >= bottom_threshold || b.width() > 580 {
            out[i].role = BlockRole::Prompt;
            prompt_count += 1;
        } else {
            out[i].role = BlockRole::Choice;
            choice_count += 1;
        }
    }
    if !(prompt_count > 0 && choice_count > 0) {
        for (i, cb) in out.iter_mut().enumerate() {
            if !speaker_indices.contains(&i) {
                cb.role = BlockRole::Dialogue;
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct SlotSamples {
    xs: Vec<f32>,
    ys: Vec<f32>,
    line_hs: Vec<f32>,
    last_text: String,
}

impl SlotSamples {
    fn reset(&mut self, x: f32, y: f32, line_h: f32, text: &str) {
        self.xs.clear();
        self.ys.clear();
        self.line_hs.clear();
        self.xs.push(x);
        self.ys.push(y);
        self.line_hs.push(line_h);
        self.last_text = text.to_string();
    }

    fn push(&mut self, x: f32, y: f32, line_h: f32, text: &str) {
        const CAP: usize = 16;
        if self.xs.len() >= CAP {
            self.xs.remove(0);
            self.ys.remove(0);
            self.line_hs.remove(0);
        }
        self.xs.push(x);
        self.ys.push(y);
        self.line_hs.push(line_h);
        self.last_text = text.to_string();
    }
}

fn median_f32(values: &[f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    }
}

fn update_slot(
    slot: &mut Option<LayoutSlot>,
    samples: &mut SlotSamples,
    obs_rect: NormRect,
    obs_line_h_norm: f32,
    obs_text: &str,
    dirty: &mut bool,
) {
    if !obs_text.is_empty() && samples.last_text == obs_text {
        return;
    }
    match slot {
        None => {
            samples.reset(obs_rect.x, obs_rect.y, obs_line_h_norm, obs_text);
            *slot = Some(LayoutSlot {
                rect: obs_rect,
                baseline_line_h_norm: obs_line_h_norm,
                dark_background: None,
                observations: 1,
                consecutive_misses: 0,
                status: SlotStatus::Candidate,
            });
        }
        Some(s) if s.status == SlotStatus::Candidate => {
            if s.rect.matches_band(obs_rect, SLOT_DRIFT_TOLERANCE) {
                samples.push(obs_rect.x, obs_rect.y, obs_line_h_norm, obs_text);
                let med_x = median_f32(&samples.xs);
                let med_y = median_f32(&samples.ys);
                let med_lh = median_f32(&samples.line_hs);
                let max_reasonable_w = (s.rect.w * 2.2).max(0.18);
                let max_reasonable_h = (s.rect.h * 2.2).max(0.08);
                let right = if obs_rect.w <= max_reasonable_w {
                    s.rect.right().max(obs_rect.right())
                } else {
                    s.rect.right()
                };
                let bottom = if obs_rect.h <= max_reasonable_h {
                    s.rect.bottom().max(obs_rect.bottom())
                } else {
                    s.rect.bottom()
                };
                s.rect = NormRect {
                    x: med_x,
                    y: med_y,
                    w: (right - med_x).max(s.rect.w).min(1.0 - med_x),
                    h: (bottom - med_y).max(s.rect.h).min(1.0 - med_y),
                };
                s.baseline_line_h_norm = med_lh;
                s.observations = s.observations.saturating_add(1);
                s.consecutive_misses = 0;
                if s.observations >= SLOT_PROMOTION_OBSERVATIONS {
                    s.status = SlotStatus::Proved;
                    *dirty = true;
                }
            } else {
                samples.reset(obs_rect.x, obs_rect.y, obs_line_h_norm, obs_text);
                *s = LayoutSlot {
                    rect: obs_rect,
                    baseline_line_h_norm: obs_line_h_norm,
                    dark_background: None,
                    observations: 1,
                    consecutive_misses: 0,
                    status: SlotStatus::Candidate,
                };
            }
        }
        Some(s) => {
            let (ocx, ocy) = obs_rect.center();
            if s.rect
                .expanded(SLOT_MARGIN_NORM + SLOT_DRIFT_TOLERANCE)
                .contains_point(ocx, ocy)
            {
                samples.last_text = obs_text.to_string();
                s.consecutive_misses = 0;
                s.observations = s.observations.saturating_add(1);
                let max_reasonable_w = (s.rect.w * 1.4).max(0.18);
                let max_reasonable_h = (s.rect.h * 1.6).max(0.08);
                let new_right = if obs_rect.w <= max_reasonable_w {
                    s.rect.right().max(obs_rect.right()).min(1.0)
                } else {
                    s.rect.right()
                };
                let new_bottom = if obs_rect.h <= max_reasonable_h {
                    s.rect.bottom().max(obs_rect.bottom()).min(1.0)
                } else {
                    s.rect.bottom()
                };
                let grew = (new_right - s.rect.right()) > 0.005
                    || (new_bottom - s.rect.bottom()) > 0.005;
                if grew {
                    s.rect.w = (new_right - s.rect.x).max(s.rect.w);
                    s.rect.h = (new_bottom - s.rect.y).max(s.rect.h);
                    *dirty = true;
                }
            } else {
                samples.last_text = obs_text.to_string();
                s.consecutive_misses = s.consecutive_misses.saturating_add(1);
                if s.consecutive_misses >= SLOT_DECAY_MISSES {
                    samples.reset(obs_rect.x, obs_rect.y, obs_line_h_norm, obs_text);
                    *s = LayoutSlot {
                        rect: obs_rect,
                        baseline_line_h_norm: obs_line_h_norm,
                        dark_background: None,
                        observations: 1,
                        consecutive_misses: 0,
                        status: SlotStatus::Candidate,
                    };
                    *dirty = true;
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct VnLayoutTracker {
    adv_anchor: Option<Rect>,
    choice_hold_rects: Vec<Rect>,
    choice_hold_misses: u32,
    deadband_px: i32,
    nvl_seen: Vec<(i32, String)>,
    dialogue_slot: Option<LayoutSlot>,
    speaker_slot: Option<LayoutSlot>,
    choice_region: Option<LayoutSlot>,
    dialogue_samples: SlotSamples,
    speaker_samples: SlotSamples,
    choice_samples: SlotSamples,
    profile_dirty: bool,
}

impl Default for VnLayoutTracker {
    fn default() -> Self {
        Self::new(12)
    }
}

impl VnLayoutTracker {
    pub fn new(deadband_px: i32) -> Self {
        Self {
            adv_anchor: None,
            choice_hold_rects: Vec::new(),
            choice_hold_misses: 0,
            deadband_px: deadband_px.max(0),
            nvl_seen: Vec::new(),
            dialogue_slot: None,
            speaker_slot: None,
            choice_region: None,
            dialogue_samples: SlotSamples::default(),
            speaker_samples: SlotSamples::default(),
            choice_samples: SlotSamples::default(),
            profile_dirty: false,
        }
    }

    pub fn from_profile(profile: VnLayoutProfile, deadband_px: i32) -> Self {
        let mut tracker = Self::new(deadband_px);
        tracker.dialogue_slot = profile.dialogue_slot;
        tracker.speaker_slot = profile.speaker_slot;
        tracker.choice_region = profile.choice_region;
        tracker
    }

    pub fn to_profile(&self, profile_key: impl Into<String>) -> VnLayoutProfile {
        VnLayoutProfile {
            schema_version: LAYOUT_SCHEMA_VERSION,
            profile_key: profile_key.into(),
            dialogue_slot: self.dialogue_slot.clone(),
            speaker_slot: self.speaker_slot.clone(),
            choice_region: self.choice_region.clone(),
        }
    }

    pub fn dialogue_slot(&self) -> Option<&LayoutSlot> {
        self.dialogue_slot.as_ref()
    }

    pub fn speaker_slot(&self) -> Option<&LayoutSlot> {
        self.speaker_slot.as_ref()
    }

    pub fn choice_region(&self) -> Option<&LayoutSlot> {
        self.choice_region.as_ref()
    }

    pub fn has_proved_speaker_slot(&self) -> bool {
        self.speaker_slot
            .as_ref()
            .map(|s| s.status == SlotStatus::Proved)
            .unwrap_or(false)
    }

    pub fn proved_dialogue_slot(&self) -> Option<&LayoutSlot> {
        self.dialogue_slot
            .as_ref()
            .filter(|s| s.status == SlotStatus::Proved)
    }

    pub fn proved_speaker_slot(&self) -> Option<&LayoutSlot> {
        self.speaker_slot
            .as_ref()
            .filter(|s| s.status == SlotStatus::Proved)
    }

    pub fn profile_dirty(&self) -> bool {
        self.profile_dirty
    }

    pub fn clear_profile_dirty(&mut self) {
        self.profile_dirty = false;
    }

    pub fn observe_slot_polarity(&mut self, is_speaker: bool, dark_background: bool) {
        let target = if is_speaker {
            &mut self.speaker_slot
        } else {
            &mut self.dialogue_slot
        };
        if let Some(slot) = target {
            if slot.dark_background != Some(dark_background) {
                slot.dark_background = Some(dark_background);
                if slot.status == SlotStatus::Proved {
                    self.profile_dirty = true;
                }
            }
        }
    }

    pub fn classify(
        &mut self,
        blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
    ) -> VnSceneArchetype {
        self.classify_with_occlusion(blocks, viewport_w, viewport_h, false)
    }

    pub fn classify_with_occlusion(
        &mut self,
        mut blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
        occluded: bool,
    ) -> VnSceneArchetype {
        if blocks.is_empty() {
            self.adv_anchor = None;
            self.nvl_seen.clear();
            self.choice_hold_rects.clear();
            self.choice_hold_misses = 0;
            return VnSceneArchetype::Empty;
        }

        blocks.sort_by_key(|b| (b.top, b.left));

        let all_in_proved_adv_slots = self.proved_dialogue_slot().is_some_and(|dlg_slot| {
            let dlg_band = dlg_slot.rect.expanded(SLOT_MARGIN_NORM);
            let sp_band = self
                .proved_speaker_slot()
                .map(|s| s.rect.expanded(SLOT_MARGIN_NORM));
            blocks.iter().all(|b| {
                let (cx, cy) = NormRect::from_rect(b.rect(), viewport_w, viewport_h).center();
                dlg_band.contains_point(cx, cy)
                    || sp_band
                        .map(|sb| sb.contains_point(cx, cy) && is_speaker_nameplate_text(&b.combined_text))
                        .unwrap_or(false)
            })
        });

        if !all_in_proved_adv_slots {
            let choice_blocks = split_horizontal_choice_blocks(&blocks);
            if let Some(menu) =
                detect_choice_menu(&choice_blocks, viewport_w, viewport_h, self.choice_region.as_ref())
            {
                if !occluded {
                    if let VnSceneArchetype::ChoiceMenu { ref choices, .. } = menu {
                        if let Some(union) = union_blocks_rect(choices) {
                            let norm = NormRect::from_rect(union, viewport_w, viewport_h);
                            let avg_lh = choices
                                .iter()
                                .map(|c| c.avg_line_height.max(1) as f32)
                                .sum::<f32>()
                                / choices.len().max(1) as f32;
                            let lh_norm = avg_lh / viewport_h.max(1) as f32;
                            let sig: String = choices
                                .iter()
                                .map(|c| c.combined_text.as_str())
                                .collect::<Vec<_>>()
                                .join("|");
                            update_slot(
                                &mut self.choice_region,
                                &mut self.choice_samples,
                                norm,
                                lh_norm,
                                &sig,
                                &mut self.profile_dirty,
                            );
                        }
                    }
                }
                if let VnSceneArchetype::ChoiceMenu { ref choices, .. } = menu {
                    self.choice_hold_rects = choices.iter().map(|c| c.rect()).collect();
                    self.choice_hold_misses = 0;
                }
                self.adv_anchor = None;
                self.nvl_seen.clear();
                return menu;
            }
        }

        if !occluded
            && !all_in_proved_adv_slots
            && !self.choice_hold_rects.is_empty()
            && self.choice_hold_misses < SLOT_DECAY_MISSES
        {
            let mut chosen: Vec<usize> = Vec::new();
            for (i, b) in blocks.iter().enumerate() {
                if b.lines.len() > 2 || b.combined_text.trim().chars().count() > 32 {
                    continue;
                }
                let br = b.rect();
                let matches_prev = self.choice_hold_rects.iter().any(|prev| {
                    let ox = prev.right.min(br.right) - prev.left.max(br.left);
                    let oy = prev.bottom.min(br.bottom) - prev.top.max(br.top);
                    let min_h = prev.height().min(br.height()).max(1);
                    let min_w = prev.width().min(br.width()).max(1);
                    oy * 100 >= min_h * 60 && ox * 100 >= min_w * 40
                });
                if matches_prev {
                    chosen.push(i);
                }
            }
            if !chosen.is_empty() {
                self.choice_hold_misses = self.choice_hold_misses.saturating_add(1);
                let choices: Vec<DialogueBlock> =
                    chosen.iter().map(|&i| blocks[i].clone()).collect();
                let remaining: Vec<DialogueBlock> = blocks
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| !chosen.contains(i))
                    .map(|(_, b)| b)
                    .collect();
                self.adv_anchor = None;
                self.nvl_seen.clear();
                return VnSceneArchetype::ChoiceMenu {
                    choices,
                    prompt: None,
                    extra_blocks: remaining,
                };
            }
        }

        self.choice_hold_rects.clear();
        self.choice_hold_misses = 0;

        if is_nvl_page(&blocks, viewport_w, viewport_h) {
            let first_top = blocks[0].top;
            let first_text = &blocks[0].combined_text;
            let page_turned = self
                .nvl_seen
                .first()
                .map(|(y, t)| (y - first_top).abs() > 28 || t != first_text)
                .unwrap_or(true);
            if page_turned {
                self.nvl_seen.clear();
            }

            let mut pinned = Vec::new();
            let mut fresh = Vec::new();
            for block in blocks {
                let already_seen = self.nvl_seen.iter().any(|(y, t)| {
                    (y - block.top).abs() <= 24 && t == &block.combined_text
                });
                if already_seen {
                    pinned.push(block);
                } else {
                    self.nvl_seen.push((block.top, block.combined_text.clone()));
                    fresh.push(block);
                }
            }
            self.adv_anchor = None;
            return VnSceneArchetype::NvlPage {
                pinned_blocks: pinned,
                new_blocks: fresh,
            };
        }

        self.nvl_seen.clear();

        let proved_speaker = self.proved_speaker_slot().cloned();
        let proved_dialogue = self.proved_dialogue_slot().cloned();

        let mut speaker: Option<DialogueBlock> = None;
        if let Some(ref sp_slot) = proved_speaker {
            let sp_band = sp_slot.rect.expanded(SLOT_MARGIN_NORM);
            if let Some(idx) = blocks.iter().position(|b| {
                let norm = NormRect::from_rect(b.rect(), viewport_w, viewport_h);
                let (cx, cy) = norm.center();
                sp_band.contains_point(cx, cy) && is_speaker_nameplate_text(&b.combined_text)
            }) {
                if blocks.len() >= 2 {
                    speaker = Some(blocks.remove(idx));
                }
            }
        }

        let (body, extra_blocks, snapped_to_proved) = if let Some(ref dlg_slot) = proved_dialogue {
            let dlg_band = dlg_slot.rect.expanded(SLOT_MARGIN_NORM);
            let mut inside = Vec::new();
            let mut outside = Vec::new();
            for b in blocks {
                let norm = NormRect::from_rect(b.rect(), viewport_w, viewport_h);
                let (cx, cy) = norm.center();
                if dlg_band.contains_point(cx, cy) {
                    inside.push(b);
                } else {
                    outside.push(b);
                }
            }
            if !inside.is_empty() {
                let mut merged = inside.remove(0);
                for b in inside {
                    merge_into(&mut merged, b);
                }
                (merged, outside, true)
            } else {
                let (fb_sp, fb_body, fb_extra) = if speaker.is_none() {
                    split_adv_speaker_and_body(outside)
                } else {
                    let (b, e) = merge_dialogue_body(outside);
                    (None, b, e)
                };
                if speaker.is_none() {
                    speaker = fb_sp;
                }
                (fb_body, fb_extra, false)
            }
        } else {
            let (fb_sp, fb_body, fb_extra) = if speaker.is_none() {
                split_adv_speaker_and_body(blocks)
            } else {
                let (b, e) = merge_dialogue_body(blocks);
                (None, b, e)
            };
            if speaker.is_none() {
                speaker = fb_sp;
            }
            (fb_body, fb_extra, false)
        };

        let mut body = body;
        let raw_rect = body.rect();
        let raw_norm = NormRect::from_rect(raw_rect, viewport_w, viewport_h);
        let raw_lh_norm = body.avg_line_height.max(1) as f32 / viewport_h.max(1) as f32;

        if !occluded {
            update_slot(
                &mut self.dialogue_slot,
                &mut self.dialogue_samples,
                raw_norm,
                raw_lh_norm,
                &body.combined_text,
                &mut self.profile_dirty,
            );
            if let Some(ref sp) = speaker {
                let sp_norm = NormRect::from_rect(sp.rect(), viewport_w, viewport_h);
                let sp_lh_norm = sp.avg_line_height.max(1) as f32 / viewport_h.max(1) as f32;
                update_slot(
                    &mut self.speaker_slot,
                    &mut self.speaker_samples,
                    sp_norm,
                    sp_lh_norm,
                    &sp.combined_text,
                    &mut self.profile_dirty,
                );
            }
        }

        let anchor_rect = if snapped_to_proved {
            if let Some(dlg_slot) = self.proved_dialogue_slot() {
                let slot_px = dlg_slot.rect.to_pixels(viewport_w, viewport_h);
                let baseline_lh = (dlg_slot.baseline_line_h_norm * viewport_h.max(1) as f32)
                    .round()
                    .max(12.0) as i32;
                body.avg_line_height = baseline_lh;
                Rect {
                    left: slot_px.left,
                    top: slot_px.top,
                    right: slot_px.right.max(raw_rect.right),
                    bottom: slot_px.bottom.max(raw_rect.bottom),
                }
            } else {
                stabilize_anchor(self.adv_anchor, raw_rect, self.deadband_px)
            }
        } else {
            stabilize_anchor(self.adv_anchor, raw_rect, self.deadband_px)
        };
        self.adv_anchor = Some(anchor_rect);

        VnSceneArchetype::AdvDialogue {
            speaker,
            body,
            extra_blocks,
            anchor_rect,
        }
    }

    pub fn reset(&mut self) {
        self.adv_anchor = None;
        self.nvl_seen.clear();
    }
}

fn union_blocks_rect(blocks: &[DialogueBlock]) -> Option<Rect> {
    let mut iter = blocks.iter();
    let first = iter.next()?;
    let mut r = first.rect();
    for b in iter {
        r.left = r.left.min(b.left);
        r.top = r.top.min(b.top);
        r.right = r.right.max(b.right);
        r.bottom = r.bottom.max(b.bottom);
    }
    Some(r)
}

fn is_choice_body_like_line(b: &DialogueBlock) -> bool {
    let t = b.combined_text.trim();
    t.contains('、') || t.ends_with('。') || b.width() > 360 || b.lines.len() >= 3
}

fn window_has_speaker_body_pair(win: &[DialogueBlock]) -> bool {
    win.windows(2).any(|pair| {
        is_speaker_above_body(&pair[0], &pair[1]) && is_choice_body_like_line(&pair[1])
    })
}

fn window_is_prose_lines(win: &[DialogueBlock], viewport_w: i32) -> bool {
    let min_w = (viewport_w.max(1) as f32 * 0.35) as i32;
    win.iter()
        .all(|b| b.width() >= min_w && b.combined_text.trim().chars().count() >= 8)
}

fn detect_choice_menu(
    blocks: &[DialogueBlock],
    viewport_w: i32,
    viewport_h: i32,
    choice_region: Option<&LayoutSlot>,
) -> Option<VnSceneArchetype> {
    if blocks.len() < 2 {
        return None;
    }

    let mut ordered: Vec<DialogueBlock> = blocks.to_vec();
    ordered.sort_by_key(|b| (b.top, b.left));

    let bottom_cutoff = (viewport_h as f32 * 0.68) as i32;
    let mut upper = Vec::new();
    let mut lower = Vec::new();

    for b in &ordered {
        if b.top >= bottom_cutoff {
            lower.push(b.clone());
        } else {
            upper.push(b.clone());
        }
    }

    if upper.len() >= 2 && upper.len() <= 6 {
        let aligned = is_horizontal_choice_row(&upper) || is_vertical_choice_column(&upper);
        if aligned
            && !window_has_speaker_body_pair(&upper)
            && !window_is_prose_lines(&upper, viewport_w)
        {
            let mut iter = lower.into_iter();
            return Some(VnSceneArchetype::ChoiceMenu {
                choices: upper,
                prompt: iter.next(),
                extra_blocks: iter.collect(),
            });
        }
    }

    let choice_band = choice_region.map(|slot| slot.rect.expanded(SLOT_MARGIN_NORM));
    let vw = viewport_w.max(1) as f32;
    let vh = viewport_h.max(1) as f32;
    let max_win = ordered.len().min(6);
    let mut window_sets: Vec<Vec<usize>> = Vec::new();
    let mut seen_windows: HashSet<Vec<usize>> = HashSet::new();
    for len in 2..=max_win {
        for start in 0..=(ordered.len() - len) {
            let set: Vec<usize> = (start..start + len).collect();
            if seen_windows.insert(set.clone()) {
                window_sets.push(set);
            }
        }
    }
    for anchor in &ordered {
        let acx = (anchor.left + anchor.right) / 2;
        let corridor: Vec<usize> = ordered
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                let bcx = (b.left + b.right) / 2;
                (b.left - anchor.left).abs() <= 90 || (bcx - acx).abs() <= 90
            })
            .map(|(i, _)| i)
            .collect();
        let cmax = corridor.len().min(6);
        for len in 2..=cmax {
            for cstart in 0..=(corridor.len() - len) {
                let set: Vec<usize> = corridor[cstart..cstart + len].to_vec();
                if seen_windows.insert(set.clone()) {
                    window_sets.push(set);
                }
            }
        }
    }

    let mut best: Option<((i32, i32, i32, i32), Vec<usize>)> = None;
    for indices in window_sets {
        let len = indices.len();
        let win: Vec<DialogueBlock> = indices.iter().map(|&i| ordered[i].clone()).collect();
        let aligned = is_horizontal_choice_row(&win) || is_vertical_choice_column(&win);
        if !aligned || window_has_speaker_body_pair(&win) || window_is_prose_lines(&win, viewport_w) {
            continue;
        }
        let band_ratio = if let Some(band) = choice_band {
            let hits = win
                .iter()
                .filter(|b| {
                    let r = b.rect();
                    let nx = ((r.left + r.right) / 2) as f32 / vw;
                    let ny = ((r.top + r.bottom) / 2) as f32 / vh;
                    band.contains_point(nx, ny)
                })
                .count();
            (hits as i32 * 100) / len as i32
        } else {
            0
        };
        let upper_count = win.iter().filter(|b| b.top < bottom_cutoff).count() as i32;
        let upper_ratio = (upper_count * 100) / len as i32;
        let mean_top = win.iter().map(|b| b.top).sum::<i32>() / len as i32;
        let score = (band_ratio, upper_ratio, len as i32, -mean_top);
        if best.as_ref().map_or(true, |(b, _)| score > *b) {
            best = Some((score, indices));
        }
    }

    let (_, choice_indices) = best?;
    let choices: Vec<DialogueBlock> = choice_indices.iter().map(|&i| ordered[i].clone()).collect();
    let remaining: Vec<DialogueBlock> = ordered
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !choice_indices.contains(i))
        .map(|(_, b)| b)
        .collect();
    let mut iter = remaining.into_iter();

    Some(VnSceneArchetype::ChoiceMenu {
        choices,
        prompt: iter.next(),
        extra_blocks: iter.collect(),
    })
}

fn is_horizontal_choice_row(blocks: &[DialogueBlock]) -> bool {
    if blocks.len() < 2 {
        return false;
    }
    let first = &blocks[0];
    let first_cy = (first.top + first.bottom) / 2;
    let first_h = first.height();
    let row_tolerance = (first_h as f64 * 0.5) as i32;
    for b in &blocks[1..] {
        let cy = (b.top + b.bottom) / 2;
        let h = b.height();
        let same_row = (cy - first_cy).abs() <= row_tolerance;
        let height_similar = (h as f64 - first_h as f64).abs() <= (first_h as f64 * 0.5);
        let side_by_side = b.left >= first.right || first.left >= b.right;
        if !same_row || !height_similar || !side_by_side {
            return false;
        }
    }
    true
}

fn is_vertical_choice_column(blocks: &[DialogueBlock]) -> bool {
    if blocks.len() < 2 {
        return false;
    }
    let first = &blocks[0];
    let first_cx = (first.left + first.right) / 2;
    for pair in blocks.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let gap = b.top - a.bottom;
        let left_close = (a.left - b.left).abs() <= 90;
        let center_close = (((b.left + b.right) / 2) - first_cx).abs() <= 90;
        if gap < -24 || gap > 200 || (!left_close && !center_close) {
            return false;
        }
        if a.lines.len() > 2 || b.lines.len() > 2 {
            return false;
        }
    }
    true
}

fn is_nvl_page(blocks: &[DialogueBlock], viewport_w: i32, viewport_h: i32) -> bool {
    let substantial: Vec<&DialogueBlock> = blocks
        .iter()
        .filter(|b| {
            b.width() >= (viewport_w as f32 * 0.35) as i32
                && b.combined_text.chars().count() >= 8
        })
        .collect();
    if substantial.len() < 2 {
        return false;
    }
    let min_top = substantial.iter().map(|b| b.top).min().unwrap_or(0);
    let max_bottom = substantial.iter().map(|b| b.bottom).max().unwrap_or(0);
    let span = max_bottom - min_top;
    min_top < (viewport_h as f32 * 0.45) as i32 && span >= (viewport_h as f32 * 0.38) as i32
}

fn split_adv_speaker_and_body(
    mut blocks: Vec<DialogueBlock>,
) -> (Option<DialogueBlock>, DialogueBlock, Vec<DialogueBlock>) {
    if blocks.len() >= 2 && is_speaker_above_body(&blocks[0], &blocks[1]) {
        let speaker = blocks.remove(0);
        let (body, extra) = merge_dialogue_body(blocks);
        return (Some(speaker), body, extra);
    }
    let (body, extra) = merge_dialogue_body(blocks);
    (None, body, extra)
}

fn merge_dialogue_body(mut blocks: Vec<DialogueBlock>) -> (DialogueBlock, Vec<DialogueBlock>) {
    let mut body = blocks.remove(0);
    let mut rest = blocks;
    loop {
        let mut merged = false;
        let mut i = 0;
        while i < rest.len() {
            let b = &rest[i];
            let gap = b.top - body.bottom;
            let line_h = body.avg_line_height.max(b.avg_line_height).max(1);
            let overlap = body.right.min(b.right) - body.left.max(b.left);
            let min_overlap = (body.width().min(b.width()) as f64 * 0.5) as i32;
            let body_text = body.combined_text.trim_end();
            let body_chars = body_text.chars().count();
            let body_last = body_text.chars().last();
            let body_short_menu = body_chars <= 10
                && !matches!(
                    body_last,
                    Some('、') | Some(',') | Some('。') | Some('！') | Some('？') | Some('!')
                        | Some('?') | Some('…')
                );
            if gap >= -(line_h / 2)
                && gap <= (line_h as f64 * 0.72) as i32
                && overlap >= min_overlap
                && !body_short_menu
            {
                merge_into(&mut body, rest.remove(i));
                merged = true;
                break;
            }
            i += 1;
        }
        if !merged {
            break;
        }
    }
    (body, rest)
}

fn merge_into(acc: &mut DialogueBlock, b: DialogueBlock) {
    acc.left = acc.left.min(b.left);
    acc.top = acc.top.min(b.top);
    acc.right = acc.right.max(b.right);
    acc.bottom = acc.bottom.max(b.bottom);
    acc.combined_text.push('\n');
    acc.combined_text.push_str(&b.combined_text);
    acc.lines.extend(b.lines);
}

fn stabilize_anchor(prev: Option<Rect>, raw: Rect, deadband_px: i32) -> Rect {
    let Some(prev) = prev else {
        return raw;
    };
    let dx = (raw.left - prev.left).abs();
    let dy = (raw.top - prev.top).abs();
    let (left, top) = if dx <= deadband_px && dy <= deadband_px {
        (prev.left, prev.top)
    } else {
        (raw.left, raw.top)
    };
    Rect {
        left,
        top,
        right: raw.right,
        bottom: raw.bottom,
    }
}

fn split_horizontal_choice_blocks(blocks: &[DialogueBlock]) -> Vec<DialogueBlock> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.lines.len() >= 2 {
            let mut sorted = block.lines.clone();
            sorted.sort_by_key(|l| l.left);
            let first = &sorted[0];
            let first_cy = first.top + first.height / 2;
            let same_row = sorted.iter().all(|l| {
                let cy = l.top + l.height / 2;
                (cy - first_cy).abs() <= (first.height / 2).max(6)
            });
            let has_wide_gap = sorted.windows(2).any(|w| {
                let gap = w[1].left - w[0].right();
                let min_gap = (w[0].height.max(w[1].height) as f32 * 1.2) as i32;
                gap >= min_gap.max(18)
            });
            if same_row && has_wide_gap {
                for line in sorted {
                    out.push(DialogueBlock {
                        left: line.left,
                        top: line.top,
                        right: line.right(),
                        bottom: line.bottom(),
                        combined_text: line.text.clone(),
                        avg_line_height: line.height.max(1),
                        lines: vec![line],
                    });
                }
                continue;
            }
        }
        if block.lines.len() == 1 {
            let text = block.combined_text.trim();
            let parts: Vec<&str> = if text.contains('\u{3000}') {
                text.split('\u{3000}')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect()
            } else if text.contains("  ") {
                text.split("  ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            if parts.len() >= 2 && parts.len() <= 4 && parts.iter().all(|p| p.chars().count() <= 14) {
                let total_chars: usize = parts.iter().map(|p| p.chars().count().max(1)).sum();
                let mut cursor_x = block.left;
                let total_w = block.width().max(1);
                for (idx, part) in parts.iter().enumerate() {
                    let share = ((part.chars().count().max(1) as f32 / total_chars as f32)
                        * total_w as f32)
                        .round() as i32;
                    let w = if idx + 1 == parts.len() {
                        (block.right - cursor_x).max(1)
                    } else {
                        share.max(1)
                    };
                    let line = OcrLine {
                        text: (*part).to_string(),
                        left: cursor_x,
                        top: block.top,
                        width: w,
                        height: block.height(),
                        conf: block.lines[0].conf,
                    };
                    out.push(DialogueBlock {
                        left: line.left,
                        top: line.top,
                        right: line.right(),
                        bottom: line.bottom(),
                        combined_text: line.text.clone(),
                        avg_line_height: block.avg_line_height,
                        lines: vec![line],
                    });
                    cursor_x += w;
                }
                continue;
            }
        }
        out.push(block.clone());
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HudKey {
    bx: i32,
    by: i32,
    bw: i32,
    bh: i32,
    text: String,
}

impl HudKey {
    fn from_block(block: &DialogueBlock) -> Self {
        Self {
            bx: block.left / 12,
            by: block.top / 12,
            bw: block.width() / 12,
            bh: block.height() / 12,
            text: block.combined_text.trim().to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HudEntry {
    count: u32,
    absent: u32,
}

const MAX_ABSENT_GENERATIONS: u32 = 3;

#[derive(Debug, Clone)]
pub struct StaticHudFilter {
    persistence_counts: HashMap<HudKey, HudEntry>,
    suppress_threshold: u32,
    prev_dialogue_sig: Option<String>,
}

impl Default for StaticHudFilter {
    fn default() -> Self {
        Self::new(3)
    }
}

impl StaticHudFilter {
    pub fn new(suppress_threshold: u32) -> Self {
        Self {
            persistence_counts: HashMap::new(),
            suppress_threshold: suppress_threshold.max(2),
            prev_dialogue_sig: None,
        }
    }

    pub fn filter_scene(
        &mut self,
        blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
        scan_offset: (i32, i32),
    ) -> Vec<DialogueBlock> {
        let dialogue_sig = dialogue_signature(&blocks, viewport_w, viewport_h, scan_offset);
        let dialogue_changed = self.prev_dialogue_sig.as_deref() != Some(dialogue_sig.as_str());

        let bodies: Vec<DialogueBlock> = blocks
            .iter()
            .filter(|b| {
                b.combined_text.chars().count() > 14
                    || b.width() >= (viewport_w as f32 * 0.3) as i32
            })
            .cloned()
            .collect();

        let mut present_keys: Vec<HudKey> = Vec::new();
        for block in &blocks {
            if !is_hud_candidate(block, &bodies, viewport_w, viewport_h, scan_offset) {
                continue;
            }
            let key = HudKey::from_block(block);
            if dialogue_changed {
                let entry = self.persistence_counts.entry(key.clone()).or_default();
                entry.count = entry.count.saturating_add(1);
            }
            present_keys.push(key);
        }

        let present_set: HashSet<&HudKey> = present_keys.iter().collect();
        for (key, entry) in self.persistence_counts.iter_mut() {
            if present_set.contains(key) {
                entry.absent = 0;
            } else {
                entry.absent += 1;
            }
        }
        self.persistence_counts
            .retain(|_, entry| entry.absent <= MAX_ABSENT_GENERATIONS);

        let mut out = Vec::with_capacity(blocks.len());
        for block in blocks {
            if !is_hud_candidate(&block, &bodies, viewport_w, viewport_h, scan_offset) {
                out.push(block);
                continue;
            }
            let key = HudKey::from_block(&block);
            if self
                .persistence_counts
                .get(&key)
                .map(|e| e.count)
                .unwrap_or(0)
                < self.suppress_threshold
            {
                out.push(block);
            }
        }

        self.prev_dialogue_sig = Some(dialogue_sig);
        out
    }

    pub fn reset(&mut self) {
        self.persistence_counts.clear();
        self.prev_dialogue_sig = None;
    }
}

fn dialogue_signature(
    blocks: &[DialogueBlock],
    viewport_w: i32,
    viewport_h: i32,
    scan_offset: (i32, i32),
) -> String {
    let mut texts: Vec<&str> = blocks
        .iter()
        .filter(|b| !positional_hud(b, viewport_w, viewport_h, scan_offset))
        .map(|b| b.combined_text.trim())
        .collect();
    texts.sort_unstable();
    texts.join("|")
}

fn positional_hud(
    block: &DialogueBlock,
    viewport_w: i32,
    viewport_h: i32,
    scan_offset: (i32, i32),
) -> bool {
    let abs_left = scan_offset.0 + block.left;
    let abs_right = scan_offset.0 + block.right;
    let abs_top = scan_offset.1 + block.top;
    let abs_bottom = scan_offset.1 + block.bottom;
    let in_top_strip = abs_bottom <= (viewport_h as f32 * 0.16) as i32;
    let in_bottom_toolbar = abs_top >= (viewport_h as f32 * 0.90) as i32;
    let in_side_corner = (abs_right <= (viewport_w as f32 * 0.25) as i32
        || abs_left >= (viewport_w as f32 * 0.75) as i32)
        && (abs_top <= (viewport_h as f32 * 0.20) as i32
            || abs_top >= (viewport_h as f32 * 0.90) as i32);
    in_top_strip || in_bottom_toolbar || in_side_corner
}

fn is_hud_candidate(
    block: &DialogueBlock,
    bodies: &[DialogueBlock],
    viewport_w: i32,
    viewport_h: i32,
    scan_offset: (i32, i32),
) -> bool {
    let char_count = block.combined_text.chars().count();
    if char_count > 14 {
        return false;
    }
    if crate::vn_layout::is_speaker_nameplate(block, bodies) {
        return false;
    }
    positional_hud(block, viewport_w, viewport_h, scan_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_block(text: &str, left: i32, top: i32, w: i32, h: i32, line_h: i32) -> DialogueBlock {
        let line = OcrLine {
            text: text.to_string(),
            left,
            top,
            width: w,
            height: line_h,
            conf: 95.0,
        };
        DialogueBlock {
            left,
            top,
            right: left + w,
            bottom: top + h,
            combined_text: text.to_string(),
            avg_line_height: line_h,
            lines: vec![line],
        }
    }

    #[test]
    fn slot_learning_promotes_snaps_clipped_turn_and_ignores_occluded() {
        let mut tracker = VnLayoutTracker::new(12);
        let turns = [
            ("陽介", "今日は放課後にジュネスへ行こうぜ！", 0, 0),
            ("千枝", "うん、肉丼でも食べてから作戦会議ね。", 4, 2),
            ("雪子", "私も準備できたらすぐ向かうね。", -3, -2),
        ];

        for (sp, dlg, dx, dy) in turns {
            let speaker = mk_block(sp, 220 + dx, 740 + dy, 160, 36, 32);
            let body = mk_block(dlg, 220 + dx, 800 + dy, 1080, 96, 36);
            tracker.classify(vec![speaker, body], 1920, 1080);
        }

        let dlg_slot = tracker.proved_dialogue_slot().expect("dialogue slot proved");
        let sp_slot = tracker.proved_speaker_slot().expect("speaker slot proved");
        assert_eq!(dlg_slot.status, SlotStatus::Proved);
        assert_eq!(sp_slot.status, SlotStatus::Proved);
        let obs_before_occluded = dlg_slot.observations;
        let rect_before_occluded = dlg_slot.rect;

        let clipped = mk_block("そうだな…", 250, 815, 500, 44, 20);
        let snapped = tracker.classify(vec![clipped], 1920, 1080);
        match snapped {
            VnSceneArchetype::AdvDialogue {
                body, anchor_rect, ..
            } => {
                assert!(anchor_rect.width() >= 1070);
                assert!(anchor_rect.height() >= 92);
                assert!((body.avg_line_height - 36).abs() <= 2);
            }
            other => panic!("expected AdvDialogue, got {:?}", other),
        }

        let obs_after_snap = tracker.proved_dialogue_slot().unwrap().observations;
        let occluded_block = mk_block("遮蔽された短い文", 900, 820, 200, 30, 18);
        tracker.classify_with_occlusion(vec![occluded_block], 1920, 1080, true);
        let after_occ = tracker.proved_dialogue_slot().unwrap();
        assert_eq!(after_occ.observations, obs_after_snap);
        assert_eq!(after_occ.rect.x, rect_before_occluded.x);
        assert!(obs_after_snap > obs_before_occluded);
    }

    #[test]
    fn proved_dialogue_slot_merges_ellipsis_split_lines_and_isolates_speaker_polarity() {
        let mut tracker = VnLayoutTracker::new(12);
        for (idx, (sp, dlg)) in [
            ("陽介", "おい、テレビの中って本当にあるのかよ？"),
            ("千枝", "さっき見たのは気のせいじゃないと思う。"),
            ("雪子", "もう一度みんなで確認してみましょう。"),
        ]
        .into_iter()
        .enumerate()
        {
            let speaker = mk_block(sp, 200, 740, 150, 34, 30);
            let body = mk_block(dlg, 200, 800, 1100, 104, 36);
            tracker.classify(vec![speaker, body], 1920, 1080);
            if idx == 2 {
                tracker.observe_slot_polarity(true, false);
                tracker.observe_slot_polarity(false, true);
            }
        }

        assert_eq!(tracker.proved_speaker_slot().unwrap().dark_background, Some(false));
        assert_eq!(tracker.proved_dialogue_slot().unwrap().dark_background, Some(true));

        let line1 = mk_block("つまり、そういうことか…", 200, 804, 820, 38, 36);
        let line2 = mk_block("だったら今すぐ確かめに行こう。", 200, 858, 780, 38, 36);
        let arch = tracker.classify(vec![line1, line2], 1920, 1080);
        match arch {
            VnSceneArchetype::AdvDialogue {
                body, extra_blocks, ..
            } => {
                assert!(extra_blocks.is_empty());
                assert!(body.combined_text.contains("つまり、そういうことか…"));
                assert!(body.combined_text.contains("だったら今すぐ確かめに行こう。"));
            }
            other => panic!("expected merged AdvDialogue, got {:?}", other),
        }
    }

    #[test]
    fn layout_profile_persists_atomically_scales_on_resize_and_rejects_bad_schema() {
        let mut tracker = VnLayoutTracker::new(12);
        for dlg in ["一番目の台詞です。", "二番目の台詞です。", "三番目の台詞です。"] {
            let body = mk_block(dlg, 128, 540, 1024, 144, 24);
            tracker.classify(vec![body], 1280, 720);
        }
        assert!(tracker.proved_dialogue_slot().is_some());

        let tmp_dir = std::env::temp_dir().join(format!(
            "waytrans_layout_test_{}",
            std::process::id()
        ));
        let path = tmp_dir.join("p4g.json");
        let profile = tracker.to_profile("p4g");
        profile.save_to_path(&path).expect("save layout profile");

        let loaded = VnLayoutProfile::load_from_path(&path).expect("reload layout profile");
        let slot = loaded.dialogue_slot.as_ref().expect("proved dialogue slot");
        let r_720 = slot.rect.to_pixels(1280, 720);
        let r_1080 = slot.rect.to_pixels(1920, 1080);
        assert!((r_1080.left - (r_720.left * 3 / 2)).abs() <= 2);
        assert!((r_1080.top - (r_720.top * 3 / 2)).abs() <= 2);
        assert!((r_1080.width() - (r_720.width() * 3 / 2)).abs() <= 3);
        assert!((r_1080.height() - (r_720.height() * 3 / 2)).abs() <= 3);

        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        raw["schema_version"] = serde_json::json!(LAYOUT_SCHEMA_VERSION + 99);
        std::fs::write(&path, serde_json::to_string(&raw).unwrap()).unwrap();
        let err = VnLayoutProfile::load_from_path(&path).unwrap_err();
        assert!(err.contains("schema_version"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn proved_adv_slot_does_not_force_snap_nvl_and_decays_after_five_shifted_turns() {
        let mut tracker = VnLayoutTracker::new(12);
        for dlg in ["通常の台詞一。", "通常の台詞二。", "通常の台詞三。"] {
            let body = mk_block(dlg, 200, 820, 1080, 96, 36);
            tracker.classify(vec![body], 1920, 1080);
        }
        assert_eq!(
            tracker.proved_dialogue_slot().unwrap().status,
            SlotStatus::Proved
        );

        let nvl1 = mk_block("雨が降り続く夜、窓の外では街灯が揺れていた。", 180, 140, 1100, 44, 34);
        let nvl2 = mk_block("彼女は静かに本を閉じ、机の上の封筒に手を伸ばす。", 180, 620, 1120, 44, 34);
        match tracker.classify(vec![nvl1, nvl2], 1920, 1080) {
            VnSceneArchetype::NvlPage { new_blocks, .. } => {
                assert_eq!(new_blocks.len(), 2);
                assert_eq!(new_blocks[0].top, 140);
                assert_eq!(new_blocks[1].top, 620);
            }
            other => panic!("expected NvlPage, got {:?}", other),
        }

        for idx in 0..5 {
            let shifted = mk_block(
                &format!("新しいUI位置の台詞{}", idx),
                200,
                500,
                1080,
                96,
                36,
            );
            tracker.classify(vec![shifted], 1920, 1080);
        }
        let demoted = tracker.dialogue_slot().expect("re-seeded candidate slot");
        assert_eq!(demoted.status, SlotStatus::Candidate);
        assert!((demoted.rect.y - (500.0 / 1080.0)).abs() < 0.02);

        for idx in 5..7 {
            let shifted = mk_block(
                &format!("新しいUI位置の台詞{}", idx),
                200,
                500,
                1080,
                96,
                36,
            );
            tracker.classify(vec![shifted], 1920, 1080);
        }
        let reproved = tracker.proved_dialogue_slot().expect("re-proved at new position");
        assert_eq!(reproved.status, SlotStatus::Proved);
        assert!((reproved.rect.y - (500.0 / 1080.0)).abs() < 0.02);
    }
}
