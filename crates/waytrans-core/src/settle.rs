use std::collections::HashMap;

use crate::diff::{SIGNATURE_H, SIGNATURE_W};
use crate::types::{DialogueBlock, Rect};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleDecision {
    Idle,
    Mutating { dirty_rect: Rect },
    RunOcr { dirty_rect: Rect },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    Idle,
    Mutating {
        mutating_frames: u32,
        quiet_frames: u32,
        dirty_rect: Rect,
    },
}

#[derive(Debug, Clone)]
pub struct PixelSettleGate {
    state: GateState,
    last_sig: Option<Vec<u8>>,
    required_quiet_frames: u32,
    max_mutating_frames: u32,
    cell_delta: u8,
    min_changed_cells: usize,
    pad_px: i32,
}

impl Default for PixelSettleGate {
    fn default() -> Self {
        Self::new(2, 12, 6, 24)
    }
}

impl PixelSettleGate {
    pub fn new(
        required_quiet_frames: u32,
        cell_delta: u8,
        min_changed_cells: usize,
        pad_px: i32,
    ) -> Self {
        Self {
            state: GateState::Idle,
            last_sig: None,
            required_quiet_frames: required_quiet_frames.max(1),
            max_mutating_frames: 8,
            cell_delta,
            min_changed_cells: min_changed_cells.max(1),
            pad_px: pad_px.max(0),
        }
    }

    pub fn with_max_mutating_frames(mut self, frames: u32) -> Self {
        self.max_mutating_frames = frames.max(1);
        self
    }

    pub fn observe(&mut self, sig: Vec<u8>, frame_w: u32, frame_h: u32) -> SettleDecision {
        let Some(prev) = &self.last_sig else {
            self.last_sig = Some(sig);
            let full = Rect::from_xywh(0, 0, frame_w as i32, frame_h as i32);
            return SettleDecision::RunOcr { dirty_rect: full };
        };

        let dirty = compute_dirty_rect(
            prev,
            &sig,
            frame_w,
            frame_h,
            self.cell_delta,
            self.min_changed_cells,
            self.pad_px,
        );
        self.last_sig = Some(sig);

        match (self.state, dirty) {
            (_, Some(new_dirty)) => {
                let (mutating_frames, merged) = match self.state {
                    GateState::Mutating {
                        mutating_frames,
                        dirty_rect,
                        ..
                    } => (mutating_frames + 1, union_rect(dirty_rect, new_dirty)),
                    GateState::Idle => (1, new_dirty),
                };
                if mutating_frames >= self.max_mutating_frames {
                    self.state = GateState::Idle;
                    SettleDecision::RunOcr { dirty_rect: merged }
                } else {
                    self.state = GateState::Mutating {
                        mutating_frames,
                        quiet_frames: 0,
                        dirty_rect: merged,
                    };
                    SettleDecision::Mutating { dirty_rect: merged }
                }
            }
            (
                GateState::Mutating {
                    mutating_frames,
                    quiet_frames,
                    dirty_rect,
                },
                None,
            ) => {
                let next_quiet = quiet_frames + 1;
                if next_quiet >= self.required_quiet_frames {
                    self.state = GateState::Idle;
                    SettleDecision::RunOcr { dirty_rect }
                } else {
                    self.state = GateState::Mutating {
                        mutating_frames,
                        quiet_frames: next_quiet,
                        dirty_rect,
                    };
                    SettleDecision::Mutating { dirty_rect }
                }
            }
            (GateState::Idle, None) => SettleDecision::Idle,
        }
    }

    pub fn sync_idle(&mut self, sig: Vec<u8>) {
        self.state = GateState::Idle;
        self.last_sig = Some(sig);
    }

    pub fn reset(&mut self) {
        self.state = GateState::Idle;
        self.last_sig = None;
    }
}

pub fn has_change_outside_rects(
    prev: &[u8],
    curr: &[u8],
    frame_w: u32,
    frame_h: u32,
    exclude: &[Rect],
    cell_delta: u8,
    min_changed_cells: usize,
) -> bool {
    let expected = (SIGNATURE_W * SIGNATURE_H) as usize;
    if prev.len() != expected || curr.len() != expected || frame_w == 0 || frame_h == 0 {
        return true;
    }
    let sx = frame_w as f64 / SIGNATURE_W as f64;
    let sy = frame_h as f64 / SIGNATURE_H as f64;
    let mut changed = 0usize;
    for cy in 0..SIGNATURE_H {
        let fy = ((cy as f64 + 0.5) * sy).floor() as i32;
        let row = (cy * SIGNATURE_W) as usize;
        for cx in 0..SIGNATURE_W {
            let fx = ((cx as f64 + 0.5) * sx).floor() as i32;
            let in_excluded = exclude
                .iter()
                .any(|r| fx >= r.left && fx < r.right && fy >= r.top && fy < r.bottom);
            if in_excluded {
                continue;
            }
            let i = row + cx as usize;
            if prev[i].abs_diff(curr[i]) >= cell_delta {
                changed += 1;
                if changed >= min_changed_cells {
                    return true;
                }
            }
        }
    }
    false
}

pub fn compute_dirty_rect(
    prev: &[u8],
    curr: &[u8],
    frame_w: u32,
    frame_h: u32,
    cell_delta: u8,
    min_changed_cells: usize,
    pad_px: i32,
) -> Option<Rect> {
    let expected = (SIGNATURE_W * SIGNATURE_H) as usize;
    if prev.len() != expected || curr.len() != expected || frame_w == 0 || frame_h == 0 {
        return None;
    }

    let mut min_cx = SIGNATURE_W;
    let mut min_cy = SIGNATURE_H;
    let mut max_cx = 0u32;
    let mut max_cy = 0u32;
    let mut changed = 0usize;

    for cy in 0..SIGNATURE_H {
        let row = (cy * SIGNATURE_W) as usize;
        for cx in 0..SIGNATURE_W {
            let i = row + cx as usize;
            if prev[i].abs_diff(curr[i]) >= cell_delta {
                changed += 1;
                min_cx = min_cx.min(cx);
                min_cy = min_cy.min(cy);
                max_cx = max_cx.max(cx);
                max_cy = max_cy.max(cy);
            }
        }
    }

    if changed < min_changed_cells {
        return None;
    }

    let sx = frame_w as f32 / SIGNATURE_W as f32;
    let sy = frame_h as f32 / SIGNATURE_H as f32;
    let left = ((min_cx as f32 * sx).floor() as i32 - pad_px).max(0);
    let top = ((min_cy as f32 * sy).floor() as i32 - pad_px).max(0);
    let right = (((max_cx + 1) as f32 * sx).ceil() as i32 + pad_px).min(frame_w as i32);
    let bottom = (((max_cy + 1) as f32 * sy).ceil() as i32 + pad_px).min(frame_h as i32);

    Some(Rect {
        left,
        top,
        right: right.max(left + 1),
        bottom: bottom.max(top + 1),
    })
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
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

        let present_set: std::collections::HashSet<&HudKey> = present_keys.iter().collect();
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
    if is_speaker_nameplate(block, bodies) {
        return false;
    }
    positional_hud(block, viewport_w, viewport_h, scan_offset)
}

fn is_speaker_nameplate(block: &DialogueBlock, bodies: &[DialogueBlock]) -> bool {
    bodies.iter().any(|body| {
        let gap = body.top - block.bottom;
        let h_overlap = block.right > body.left && block.left < body.right;
        gap >= -8 && gap <= 40 && h_overlap
    })
}
