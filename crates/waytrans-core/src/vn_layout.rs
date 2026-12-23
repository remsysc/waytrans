use crate::types::{DialogueBlock, OcrLine, Rect};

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
            self.adv_anchor = None;
            self.nvl_seen.clear();
            return VnSceneArchetype::Empty;
        }

        blocks.sort_by_key(|b| (b.top, b.left));

        let choice_blocks = split_horizontal_choice_blocks(&blocks);
        if let Some(menu) = detect_choice_menu(&choice_blocks, viewport_w, viewport_h) {
            self.adv_anchor = None;
            self.nvl_seen.clear();
            return menu;
        }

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

        let (speaker, body, extra_blocks) = split_adv_speaker_and_body(blocks);
        let raw_rect = body.rect();
        let anchor_rect = stabilize_anchor(self.adv_anchor, raw_rect, self.deadband_px);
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

fn detect_choice_menu(
    blocks: &[DialogueBlock],
    _viewport_w: i32,
    viewport_h: i32,
) -> Option<VnSceneArchetype> {
    if blocks.len() < 2 || blocks.len() > 6 {
        return None;
    }

    let bottom_cutoff = (viewport_h as f32 * 0.68) as i32;
    let mut upper = Vec::new();
    let mut lower = Vec::new();

    for b in blocks {
        if b.top >= bottom_cutoff {
            lower.push(b.clone());
        } else {
            upper.push(b.clone());
        }
    }

    let candidates = if upper.len() >= 2 { &upper } else { blocks };
    if candidates.len() < 2 {
        return None;
    }

    if is_speaker_above_body(&candidates[0], &candidates[1]) {
        return None;
    }

    let aligned = is_horizontal_choice_row(candidates) || is_vertical_choice_column(candidates);
    if !aligned {
        return None;
    }

    let (prompt, extra_blocks) = if upper.len() >= 2 {
        let mut iter = lower.into_iter();
        (iter.next(), iter.collect())
    } else {
        (None, Vec::new())
    };

    Some(VnSceneArchetype::ChoiceMenu {
        choices: candidates.to_vec(),
        prompt,
        extra_blocks,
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
