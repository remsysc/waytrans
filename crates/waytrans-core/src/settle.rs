use crate::diff::{SIGNATURE_H, SIGNATURE_W};
use crate::types::Rect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettleDecision {
    Idle,
    Mutating { dirty_rect: Rect },
    RunOcr { dirty_rect: Rect, forced: bool },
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
    anchor_sig: Option<Vec<u8>>,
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
            anchor_sig: None,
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
        self.observe_in_rois(sig, frame_w, frame_h, &[])
    }

    pub fn observe_in_rois(
        &mut self,
        sig: Vec<u8>,
        frame_w: u32,
        frame_h: u32,
        rois: &[Rect],
    ) -> SettleDecision {
        let Some(prev) = self.last_sig.as_ref() else {
            self.last_sig = Some(sig.clone());
            self.anchor_sig = Some(sig);
            let full = Rect::from_xywh(0, 0, frame_w as i32, frame_h as i32);
            return SettleDecision::RunOcr {
                dirty_rect: full,
                forced: false,
            };
        };

        let mut dirty = if rois.is_empty() {
            compute_dirty_rect(
                prev,
                &sig,
                frame_w,
                frame_h,
                self.cell_delta,
                self.min_changed_cells,
                self.pad_px,
            )
        } else {
            compute_dirty_rect_in_rois(
                prev,
                &sig,
                frame_w,
                frame_h,
                rois,
                self.cell_delta,
                self.min_changed_cells,
                self.pad_px,
            )
        };
        if dirty.is_none() && matches!(self.state, GateState::Idle) {
            if let Some(anchor) = self.anchor_sig.as_ref() {
                dirty = if rois.is_empty() {
                    compute_dirty_rect(
                        anchor,
                        &sig,
                        frame_w,
                        frame_h,
                        self.cell_delta,
                        self.min_changed_cells,
                        self.pad_px,
                    )
                } else {
                    compute_dirty_rect_in_rois(
                        anchor,
                        &sig,
                        frame_w,
                        frame_h,
                        rois,
                        self.cell_delta,
                        self.min_changed_cells,
                        self.pad_px,
                    )
                };
            }
        }
        self.last_sig = Some(sig.clone());

        let decision = match (self.state, dirty) {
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
                    SettleDecision::RunOcr {
                        dirty_rect: merged,
                        forced: true,
                    }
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
                    SettleDecision::RunOcr {
                        dirty_rect,
                        forced: false,
                    }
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
        };
        if matches!(decision, SettleDecision::RunOcr { .. }) {
            self.anchor_sig = Some(sig);
        }
        decision
    }

    pub fn is_mutating(&self) -> bool {
        matches!(self.state, GateState::Mutating { .. })
    }

    pub fn sync_idle(&mut self, sig: Vec<u8>) {
        self.state = GateState::Idle;
        self.last_sig = Some(sig.clone());
        self.anchor_sig = Some(sig);
    }

    pub fn reset(&mut self) {
        self.state = GateState::Idle;
        self.last_sig = None;
        self.anchor_sig = None;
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
    compute_dirty_rect_filtered(
        prev,
        curr,
        frame_w,
        frame_h,
        cell_delta,
        min_changed_cells,
        pad_px,
        |_, _| true,
    )
}

pub fn compute_dirty_rect_in_rois(
    prev: &[u8],
    curr: &[u8],
    frame_w: u32,
    frame_h: u32,
    rois: &[Rect],
    cell_delta: u8,
    min_changed_cells: usize,
    pad_px: i32,
) -> Option<Rect> {
    if rois.is_empty() {
        return compute_dirty_rect(
            prev,
            curr,
            frame_w,
            frame_h,
            cell_delta,
            min_changed_cells,
            pad_px,
        );
    }
    compute_dirty_rect_filtered(
        prev,
        curr,
        frame_w,
        frame_h,
        cell_delta,
        min_changed_cells,
        pad_px,
        |fx, fy| {
            rois.iter()
                .any(|r| fx >= r.left && fx < r.right && fy >= r.top && fy < r.bottom)
        },
    )
}

pub fn compute_dirty_rect_excluding(
    prev: &[u8],
    curr: &[u8],
    frame_w: u32,
    frame_h: u32,
    exclude: &[Rect],
    cell_delta: u8,
    min_changed_cells: usize,
    pad_px: i32,
) -> Option<Rect> {
    compute_dirty_rect_filtered(
        prev,
        curr,
        frame_w,
        frame_h,
        cell_delta,
        min_changed_cells,
        pad_px,
        |fx, fy| {
            !exclude
                .iter()
                .any(|r| fx >= r.left && fx < r.right && fy >= r.top && fy < r.bottom)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_dirty_rect_filtered<F>(
    prev: &[u8],
    curr: &[u8],
    frame_w: u32,
    frame_h: u32,
    cell_delta: u8,
    min_changed_cells: usize,
    pad_px: i32,
    include_cell: F,
) -> Option<Rect>
where
    F: Fn(i32, i32) -> bool,
{
    let expected = (SIGNATURE_W * SIGNATURE_H) as usize;
    if prev.len() != expected || curr.len() != expected || frame_w == 0 || frame_h == 0 {
        return None;
    }

    let sx = frame_w as f64 / SIGNATURE_W as f64;
    let sy = frame_h as f64 / SIGNATURE_H as f64;
    let mut min_cx = SIGNATURE_W;
    let mut min_cy = SIGNATURE_H;
    let mut max_cx = 0u32;
    let mut max_cy = 0u32;
    let mut changed = 0usize;

    for cy in 0..SIGNATURE_H {
        let fy = ((cy as f64 + 0.5) * sy).floor() as i32;
        let row = (cy * SIGNATURE_W) as usize;
        for cx in 0..SIGNATURE_W {
            let fx = ((cx as f64 + 0.5) * sx).floor() as i32;
            if !include_cell(fx, fy) {
                continue;
            }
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

    let sx_f32 = frame_w as f32 / SIGNATURE_W as f32;
    let sy_f32 = frame_h as f32 / SIGNATURE_H as f32;
    let left = ((min_cx as f32 * sx_f32).floor() as i32 - pad_px).max(0);
    let top = ((min_cy as f32 * sy_f32).floor() as i32 - pad_px).max(0);
    let right = (((max_cx + 1) as f32 * sx_f32).ceil() as i32 + pad_px).min(frame_w as i32);
    let bottom = (((max_cy + 1) as f32 * sy_f32).ceil() as i32 + pad_px).min(frame_h as i32);

    Some(Rect {
        left,
        top,
        right: right.max(left + 1),
        bottom: bottom.max(top + 1),
    })
}

pub fn union_rect(a: Rect, b: Rect) -> Rect {
    Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_W: u32 = 1280;
    const FRAME_H: u32 = 720;

    fn dialogue_signature(level: u8) -> Vec<u8> {
        let mut sig = vec![200u8; (SIGNATURE_W * SIGNATURE_H) as usize];
        for cy in 40..70 {
            for cx in 20..120 {
                sig[(cy * SIGNATURE_W + cx) as usize] = 10u8.saturating_add(level);
            }
        }
        sig
    }

    fn dialogue_roi() -> Rect {
        Rect::from_xywh(100, 250, 1000, 350)
    }

    #[test]
    fn slow_linear_fade_triggers_ocr_via_anchor_delta() {
        let mut gate = PixelSettleGate::new(3, 12, 8, 24);
        let roi = dialogue_roi();
        let initial = gate.observe_in_rois(dialogue_signature(0), FRAME_W, FRAME_H, &[roi]);
        assert!(matches!(
            initial,
            SettleDecision::RunOcr { forced: false, .. }
        ));

        let mut saw_mutating = false;
        for frame in 1..=12u8 {
            let decision =
                gate.observe_in_rois(dialogue_signature(frame * 8), FRAME_W, FRAME_H, &[roi]);
            if matches!(decision, SettleDecision::Mutating { .. }) {
                saw_mutating = true;
            }
        }
        assert!(saw_mutating);

        let mut settled = false;
        for _ in 0..4 {
            match gate.observe_in_rois(dialogue_signature(96), FRAME_W, FRAME_H, &[roi]) {
                SettleDecision::RunOcr { .. } => {
                    settled = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(settled);
    }

    #[test]
    fn tiny_sub_threshold_noise_stays_idle() {
        let mut gate = PixelSettleGate::new(2, 12, 8, 24);
        let roi = dialogue_roi();
        let initial = gate.observe_in_rois(dialogue_signature(0), FRAME_W, FRAME_H, &[roi]);
        assert!(matches!(
            initial,
            SettleDecision::RunOcr { forced: false, .. }
        ));
        for level in [4u8, 8, 11] {
            assert_eq!(
                gate.observe_in_rois(dialogue_signature(level), FRAME_W, FRAME_H, &[roi]),
                SettleDecision::Idle
            );
            assert!(!gate.is_mutating());
        }
    }
}
