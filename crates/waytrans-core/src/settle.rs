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
        quiet_frames: u32,
        dirty_rect: Rect,
    },
}

#[derive(Debug, Clone)]
pub struct PixelSettleGate {
    state: GateState,
    last_sig: Option<Vec<u8>>,
    required_quiet_frames: u32,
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
            cell_delta,
            min_changed_cells: min_changed_cells.max(1),
            pad_px: pad_px.max(0),
        }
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
                let merged = match self.state {
                    GateState::Mutating { dirty_rect, .. } => union_rect(dirty_rect, new_dirty),
                    GateState::Idle => new_dirty,
                };
                self.state = GateState::Mutating {
                    quiet_frames: 0,
                    dirty_rect: merged,
                };
                SettleDecision::Mutating { dirty_rect: merged }
            }
            (
                GateState::Mutating {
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
                        quiet_frames: next_quiet,
                        dirty_rect,
                    };
                    SettleDecision::Mutating { dirty_rect }
                }
            }
            (GateState::Idle, None) => SettleDecision::Idle,
        }
    }

    pub fn reset(&mut self) {
        self.state = GateState::Idle;
        self.last_sig = None;
    }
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

#[derive(Debug, Clone)]
pub struct StaticHudFilter {
    persistence_counts: HashMap<HudKey, u32>,
    suppress_threshold: u32,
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
        }
    }

    pub fn filter_scene(
        &mut self,
        blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
    ) -> Vec<DialogueBlock> {
        let mut present_keys = Vec::with_capacity(blocks.len());
        let mut has_changing_dialogue = false;

        for block in &blocks {
            let key = HudKey::from_block(block);
            let count = self.persistence_counts.get(&key).copied().unwrap_or(0);
            if count == 0 {
                has_changing_dialogue = true;
            }
            present_keys.push(key);
        }

        if has_changing_dialogue {
            for (block, key) in blocks.iter().zip(present_keys.iter()) {
                if is_hud_candidate(block, viewport_w, viewport_h) {
                    let entry = self.persistence_counts.entry(key.clone()).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
            }
        }

        self.persistence_counts
            .retain(|k, count| *count >= self.suppress_threshold || present_keys.contains(k));

        blocks
            .into_iter()
            .zip(present_keys)
            .filter(|(block, key)| {
                if !is_hud_candidate(block, viewport_w, viewport_h) {
                    return true;
                }
                self.persistence_counts.get(key).copied().unwrap_or(0) < self.suppress_threshold
            })
            .map(|(block, _)| block)
            .collect()
    }
}

fn is_hud_candidate(block: &DialogueBlock, viewport_w: i32, viewport_h: i32) -> bool {
    let char_count = block.combined_text.chars().count();
    if char_count > 14 {
        return false;
    }
    let in_top_strip = block.bottom <= (viewport_h as f32 * 0.16) as i32;
    let in_bottom_toolbar = block.top >= (viewport_h as f32 * 0.90) as i32;
    let in_side_corner = (block.right <= (viewport_w as f32 * 0.25) as i32
        || block.left >= (viewport_w as f32 * 0.75) as i32)
        && (block.top <= (viewport_h as f32 * 0.25) as i32
            || block.bottom >= (viewport_h as f32 * 0.85) as i32);
    in_top_strip || in_bottom_toolbar || in_side_corner
}
