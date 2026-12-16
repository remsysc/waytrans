use crate::types::{DialogueBlock, Rect};

#[derive(Debug, Clone, PartialEq)]
pub enum VnSceneArchetype {
    Empty,
    AdvDialogue {
        speaker: Option<DialogueBlock>,
        body: DialogueBlock,
        anchor_rect: Rect,
    },
    ChoiceMenu {
        choices: Vec<DialogueBlock>,
        prompt: Option<DialogueBlock>,
    },
    NvlPage {
        pinned_blocks: Vec<DialogueBlock>,
        new_blocks: Vec<DialogueBlock>,
    },
}

#[derive(Debug, Clone)]
pub struct VnLayoutTracker {
    adv_anchor: Option<Rect>,
    deadband_px: i32,
    nvl_seen: Vec<(i32, String)>,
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
            deadband_px: deadband_px.max(0),
            nvl_seen: Vec::new(),
        }
    }

    pub fn classify(
        &mut self,
        mut blocks: Vec<DialogueBlock>,
        viewport_w: i32,
        viewport_h: i32,
    ) -> VnSceneArchetype {
        if blocks.is_empty() {
            self.nvl_seen.clear();
            return VnSceneArchetype::Empty;
        }

        blocks.sort_by_key(|b| (b.top, b.left));

        if let Some(menu) = detect_choice_menu(&blocks, viewport_w, viewport_h) {
            self.nvl_seen.clear();
            return menu;
        }

        if is_nvl_page(&blocks, viewport_h) {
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
            return VnSceneArchetype::NvlPage {
                pinned_blocks: pinned,
                new_blocks: fresh,
            };
        }

        self.nvl_seen.clear();

        let (speaker, body) = split_adv_speaker_and_body(blocks);
        let raw_rect = body.rect();
        let anchor_rect = stabilize_anchor(self.adv_anchor, raw_rect, self.deadband_px);
        self.adv_anchor = Some(anchor_rect);

        VnSceneArchetype::AdvDialogue {
            speaker,
            body,
            anchor_rect,
        }
    }

    pub fn reset(&mut self) {
        self.adv_anchor = None;
        self.nvl_seen.clear();
    }
}

fn detect_choice_menu(
    blocks: &[DialogueBlock],
    viewport_w: i32,
    viewport_h: i32,
) -> Option<VnSceneArchetype> {
    if blocks.len() < 2 || blocks.len() > 6 {
        return None;
    }

    let bottom_cutoff = (viewport_h as f32 * 0.68) as i32;
    let mut upper = Vec::new();
    let mut lower = Vec::new();

    for b in blocks {
        if b.top >= bottom_cutoff && b.width() >= (viewport_w as f32 * 0.35) as i32 {
            lower.push(b.clone());
        } else {
            upper.push(b.clone());
        }
    }

    let candidates = if upper.len() >= 2 { &upper } else { blocks };
    if candidates.len() < 2 {
        return None;
    }

    if candidates.len() == 2 {
        let first = &candidates[0];
        let second = &candidates[1];
        let in_adv_band = second.top >= (viewport_h as f32 * 0.60) as i32;
        let looks_like_speaker_header = first.lines.len() == 1
            && first.combined_text.chars().count() <= 14
            && (first.width() as f32) < (second.width() as f32) * 0.55;
        if in_adv_band && looks_like_speaker_header {
            return None;
        }
    }

    let mut aligned = true;
    let first = &candidates[0];
    let first_cx = (first.left + first.right) / 2;
    for pair in candidates.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        let gap = b.top - a.bottom;
        let left_close = (a.left - b.left).abs() <= 48;
        let center_close = (((b.left + b.right) / 2) - first_cx).abs() <= 64;
        if gap < 6 || gap > 160 || (!left_close && !center_close) {
            aligned = false;
            break;
        }
        if a.lines.len() > 2 || b.lines.len() > 2 {
            aligned = false;
            break;
        }
    }

    if !aligned {
        return None;
    }

    let prompt = if upper.len() >= 2 {
        lower.into_iter().next()
    } else {
        None
    };

    Some(VnSceneArchetype::ChoiceMenu {
        choices: candidates.to_vec(),
        prompt,
    })
}

fn is_nvl_page(blocks: &[DialogueBlock], viewport_h: i32) -> bool {
    if blocks.len() < 2 {
        return false;
    }
    let min_top = blocks.first().map(|b| b.top).unwrap_or(0);
    let max_bottom = blocks.last().map(|b| b.bottom).unwrap_or(0);
    let span = max_bottom - min_top;
    min_top < (viewport_h as f32 * 0.45) as i32 && span >= (viewport_h as f32 * 0.38) as i32
}

fn split_adv_speaker_and_body(mut blocks: Vec<DialogueBlock>) -> (Option<DialogueBlock>, DialogueBlock) {
    if blocks.len() >= 2 {
        let first = &blocks[0];
        let second = &blocks[1];
        let vertical_gap = second.top - first.bottom;
        let is_short_header = first.lines.len() == 1
            && first.combined_text.chars().count() <= 14
            && first.width() < second.width()
            && vertical_gap >= -4
            && vertical_gap <= 80;
        if is_short_header {
            let speaker = blocks.remove(0);
            let body = merge_remaining_blocks(blocks);
            return (Some(speaker), body);
        }
    }
    let body = merge_remaining_blocks(blocks);
    (None, body)
}

fn merge_remaining_blocks(blocks: Vec<DialogueBlock>) -> DialogueBlock {
    let mut iter = blocks.into_iter();
    let mut acc = iter.next().expect("non-empty blocks");
    for b in iter {
        acc.left = acc.left.min(b.left);
        acc.top = acc.top.min(b.top);
        acc.right = acc.right.max(b.right);
        acc.bottom = acc.bottom.max(b.bottom);
        acc.combined_text.push('\n');
        acc.combined_text.push_str(&b.combined_text);
        acc.lines.extend(b.lines);
    }
    acc
}

fn stabilize_anchor(prev: Option<Rect>, raw: Rect, deadband_px: i32) -> Rect {
    let Some(prev) = prev else {
        return raw;
    };
    let dx = (raw.left - prev.left).abs();
    let dy = (raw.top - prev.top).abs();
    if dx <= deadband_px && dy <= deadband_px {
        Rect {
            left: prev.left,
            top: prev.top,
            right: prev.right.max(raw.right),
            bottom: prev.bottom.max(raw.bottom),
        }
    } else {
        raw
    }
}
