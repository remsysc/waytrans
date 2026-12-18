use std::sync::Arc;

use once_cell::sync::Lazy;
use regex::Regex;

use crate::appearance::relative_luminance;
use crate::diff::border_ring_polarity_delta;
use crate::types::{
    significant_overlap, BackgroundGradient, BackgroundPatch, DialogueBlock, MaskMode, Rect,
    TextBlockStyle,
};

static SOFT_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[…・.。、\s]+|[…・.。、\s]+$").expect("valid regex"));

/// Character-level LCS ratio in `[0.0, 1.0]`.
pub fn text_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.is_empty() || bc.is_empty() {
        return 0.0;
    }
    let m = ac.len();
    let n = bc.len();
    let mut prev = vec![0usize; n + 1];
    let mut curr = vec![0usize; n + 1];
    for &ca in &ac {
        for (j, &cb) in bc.iter().enumerate() {
            curr[j + 1] = if ca == cb {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
        curr.fill(0);
    }
    (2.0 * prev[n] as f64) / ((m + n) as f64)
}

fn strip_soft_punct(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(m) = SOFT_PUNCT_RE.find(trimmed) {
        let _ = m;
    }
    // Strip both ends via regex replace_all
    trimmed
}

fn clean_soft_punct(s: &str) -> String {
    let t = s.trim();
    let stripped = SOFT_PUNCT_RE.replace_all(t, "");
    if stripped.is_empty() {
        t.to_string()
    } else {
        stripped.into_owned()
    }
}

/// True if two OCR strings represent the same underlying source text.
pub fn is_same_source_text(a: &str, b: &str, min_similarity: f64) -> bool {
    let sa = a.trim();
    let sb = b.trim();
    if sa == sb {
        return true;
    }
    if sa.is_empty() || sb.is_empty() {
        return false;
    }
    let na = clean_soft_punct(sa);
    let nb = clean_soft_punct(sb);
    if na == nb {
        return true;
    }
    if na.chars().count().min(nb.chars().count()) <= 4 {
        return false;
    }
    let _ = strip_soft_punct;
    text_similarity(&na, &nb) >= min_similarity
}

/// True when `new_text` is a significantly longer continuation/completion of `old_text`.
pub fn is_grown_sentence(old_text: &str, new_text: &str) -> bool {
    let old_clean = clean_soft_punct(old_text);
    let new_clean = clean_soft_punct(new_text);
    if old_clean.is_empty() {
        return false;
    }
    if new_clean.chars().count() < old_clean.chars().count() + 3 {
        return false;
    }
    new_clean.starts_with(&old_clean) || new_clean.contains(&old_clean)
}

pub fn same_row_superset(
    sub_rect: Rect,
    candidate_rect: Rect,
    old_text: &str,
    new_text: &str,
) -> bool {
    let vert_overlap =
        sub_rect.bottom.min(candidate_rect.bottom) - sub_rect.top.max(candidate_rect.top);
    let min_h = sub_rect.height().min(candidate_rect.height()).max(1);
    if vert_overlap * 100 < min_h * 35 {
        return false;
    }
    let enclosed_wider = candidate_rect.left <= sub_rect.left + 24
        && candidate_rect.right >= sub_rect.right - 24
        && candidate_rect.width() >= sub_rect.width() + 24;
    if is_grown_sentence(old_text, new_text) {
        significant_overlap(sub_rect, candidate_rect, 0.25)
            || (candidate_rect.left <= sub_rect.left + 24
                && candidate_rect.right >= sub_rect.right - 24)
    } else {
        enclosed_wider
    }
}

#[inline]
pub fn same_place(a: &DialogueBlock, b: &DialogueBlock, tol: i32) -> bool {
    (a.left - b.left).abs() <= tol && (a.top - b.top).abs() <= tol
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SurfacePolarity {
    Dark,
    Light,
}

impl SurfacePolarity {
    pub fn from_bg_rgba(bg_rgba: Option<[u8; 4]>) -> Self {
        match bg_rgba {
            Some([r, g, b, _]) if relative_luminance([r, g, b]) >= 0.35 => Self::Light,
            _ => Self::Dark,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SurfaceSample {
    pub polarity: SurfacePolarity,
    pub border_sig: Vec<u8>,
    pub bg_patch: Option<Arc<BackgroundPatch>>,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
}

#[derive(Debug, Clone, Default)]
pub struct SurfacePalette {
    pub dark: Option<SurfaceSample>,
    pub light: Option<SurfaceSample>,
}

impl SurfacePalette {
    pub fn insert(&mut self, sample: SurfaceSample) {
        match sample.polarity {
            SurfacePolarity::Dark => self.dark = Some(sample),
            SurfacePolarity::Light => self.light = Some(sample),
        }
    }

    pub fn match_live(&self, live_border_sig: &[u8]) -> Option<&SurfaceSample> {
        for candidate in [self.dark.as_ref(), self.light.as_ref()]
            .into_iter()
            .flatten()
        {
            if candidate.border_sig.len() != live_border_sig.len() || live_border_sig.is_empty() {
                continue;
            }
            if border_ring_polarity_delta(&candidate.border_sig, live_border_sig) != 0 {
                continue;
            }
            let mut active = 0usize;
            let mut diff_sum = 0u32;
            let mut changed_cells = 0usize;
            for (&a, &b) in candidate.border_sig.iter().zip(live_border_sig.iter()) {
                if a == 128 || b == 128 {
                    continue;
                }
                active += 1;
                let d = a.abs_diff(b);
                diff_sum += d as u32;
                if d > 24 {
                    changed_cells += 1;
                }
            }
            if active >= 24 && changed_cells < 28 && diff_sum <= 2400 {
                return Some(candidate);
            }
        }
        None
    }

    pub fn clear(&mut self) {
        self.dark = None;
        self.light = None;
    }
}

#[derive(Debug, Clone)]
pub struct StickySubtitle {
    pub bg_patch: Option<Arc<BackgroundPatch>>,
    pub source_text: String,
    pub trans: String,
    pub src_rect: Rect,
    pub pos_x: i32,
    pub pos_y: i32,
    pub font_size: i32,
    pub max_width: i32,
    pub est_height: i32,
    pub src_patch_sig: Option<Vec<u8>>,
    pub border_sig: Option<Vec<u8>>,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
    pub surface_palette: SurfacePalette,
    pub underlay_sig: Option<Vec<u8>>,
    pub right_tail_sig: Option<Vec<u8>>,
    pub mask_mode: MaskMode,
    pub miss_count: usize,
}

#[derive(Debug)]
pub struct ReconcileResult {
    pub surviving: Vec<StickySubtitle>,
    pub new_blocks: Vec<DialogueBlock>,
    pub removed_any: bool,
    pub needs_followup_scan: bool,
    pub refreshed_indices: Vec<usize>,
}

pub struct StableReadTracker {
    required: usize,
    min_similarity: f64,
    seen: Vec<(DialogueBlock, usize)>,
}

impl StableReadTracker {
    pub fn new(required: usize, min_similarity: f64) -> Self {
        Self {
            required: required.max(1),
            min_similarity,
            seen: Vec::new(),
        }
    }

    pub fn update<F>(
        &mut self,
        blocks: &[DialogueBlock],
        fast_track_fn: F,
    ) -> (Vec<DialogueBlock>, bool)
    where
        F: Fn(&DialogueBlock) -> bool,
    {
        let mut new_seen = Vec::with_capacity(blocks.len());
        let mut stable = Vec::new();
        let mut pending = false;

        for b in blocks {
            let curr_text = b.combined_text.trim();
            let mut count = 1usize;
            for (prev, prev_count) in &self.seen {
                let prev_text = prev.combined_text.trim();
                let is_typewriter_growing = curr_text.chars().count() > prev_text.chars().count()
                    && !prev_text.is_empty()
                    && curr_text.starts_with(prev_text);
                if !is_typewriter_growing
                    && same_place(prev, b, 40)
                    && text_similarity(prev_text, curr_text) >= self.min_similarity
                {
                    count = prev_count + 1;
                    break;
                }
            }
            new_seen.push((b.clone(), count));
            if count >= self.required || fast_track_fn(b) {
                stable.push(b.clone());
            } else {
                pending = true;
            }
        }
        self.seen = new_seen;
        (stable, pending)
    }

    pub fn reset(&mut self) {
        self.seen.clear();
    }
}

/// Number of consecutive scans where all raw OCR blocks are disjoint from every
/// sticky subtitle rect before the scene-cut gate evicts all sticky subtitles at once.
pub const SCENE_CUT_DISJOINT_SCAN_THRESHOLD: usize = 2;

pub struct SubtitleReconciler {
    miss_limit: usize,
    disjoint_scan_streak: usize,
}

impl SubtitleReconciler {
    pub fn new(miss_limit: usize) -> Self {
        Self {
            miss_limit: miss_limit.max(1),
            disjoint_scan_streak: 0,
        }
    }

    pub fn reset(&mut self) {
        self.disjoint_scan_streak = 0;
    }

    pub fn reconcile<FI, FS, FR>(
        &mut self,
        sticky_subtitles: &[StickySubtitle],
        raw_blocks: &[DialogueBlock],
        stable_blocks: &[DialogueBlock],
        inplace_unchanged_fn: Option<FI>,
        source_unchanged_fn: Option<FS>,
        refresh_patch_fn: Option<FR>,
    ) -> ReconcileResult
    where
        FI: Fn(&StickySubtitle) -> bool,
        FS: Fn(&StickySubtitle) -> bool,
        FR: Fn(&StickySubtitle) -> Option<Vec<u8>>,
    {
        let any_sticky_inplace = inplace_unchanged_fn
            .as_ref()
            .is_some_and(|f| sticky_subtitles.iter().any(f));
        let all_raw_disjoint = !sticky_subtitles.is_empty()
            && !raw_blocks.is_empty()
            && !any_sticky_inplace
            && raw_blocks.iter().all(|rb| {
                sticky_subtitles
                    .iter()
                    .all(|s| !significant_overlap(s.src_rect, rb.rect(), 0.30))
            });
        if all_raw_disjoint {
            self.disjoint_scan_streak += 1;
            if self.disjoint_scan_streak >= SCENE_CUT_DISJOINT_SCAN_THRESHOLD {
                self.disjoint_scan_streak = 0;
                return ReconcileResult {
                    surviving: Vec::new(),
                    new_blocks: stable_blocks.to_vec(),
                    removed_any: true,
                    needs_followup_scan: true,
                    refreshed_indices: Vec::new(),
                };
            }
        } else {
            self.disjoint_scan_streak = 0;
        }

        let mut surviving: Vec<StickySubtitle> = Vec::new();
        let mut patch_locked_indices: Vec<usize> = Vec::new();
        let mut refreshed_indices: Vec<usize> = Vec::new();
        let mut removed_any = false;

        for sub_orig in sticky_subtitles {
            let mut sub = sub_orig.clone();

            let extended_in_raw = raw_blocks.iter().any(|rb| {
                same_row_superset(sub.src_rect, rb.rect(), &sub.source_text, &rb.combined_text)
            });
            if extended_in_raw {
                removed_any = true;
                continue;
            }

            if let Some(ref f_inplace) = inplace_unchanged_fn {
                let conflicting_raw = raw_blocks.iter().any(|rb| {
                    significant_overlap(sub.src_rect, rb.rect(), 0.35)
                        && !is_same_source_text(&sub.source_text, &rb.combined_text, 0.80)
                });
                if f_inplace(&sub) && !conflicting_raw {
                    sub.miss_count = 0;
                    surviving.push(sub);
                    continue;
                }
            }

            let matched_rb = raw_blocks.iter().find(|rb| {
                significant_overlap(sub.src_rect, rb.rect(), 0.35)
                    && is_same_source_text(&sub.source_text, &rb.combined_text, 0.75)
                    && !is_grown_sentence(&sub.source_text, &rb.combined_text)
            });
            if let Some(rb) = matched_rb {
                sub.miss_count = 0;
                let mut refreshed = false;
                let new_rect = rb.rect();
                let rect_shifted = (new_rect.left - sub.src_rect.left).abs() > 3
                    || (new_rect.top - sub.src_rect.top).abs() > 3
                    || (new_rect.right - sub.src_rect.right).abs() > 3
                    || (new_rect.bottom - sub.src_rect.bottom).abs() > 3;
                let rect_grew = new_rect.left < sub.src_rect.left - 1
                    || new_rect.right > sub.src_rect.right + 1
                    || new_rect.top < sub.src_rect.top - 1
                    || new_rect.bottom > sub.src_rect.bottom + 1;
                if rect_shifted || rect_grew {
                    sub.src_rect = new_rect;
                    refreshed = true;
                }
                if let (Some(ref f_src), Some(ref f_refresh)) =
                    (&source_unchanged_fn, &refresh_patch_fn)
                {
                    if refreshed || !f_src(&sub) {
                        if let Some(sig) = f_refresh(&sub) {
                            sub.src_patch_sig = Some(sig);
                            refreshed = true;
                        }
                    }
                }
                let idx = surviving.len();
                surviving.push(sub);
                if refreshed {
                    refreshed_indices.push(idx);
                }
                continue;
            }

            let grown_in_stable = stable_blocks.iter().any(|sb| {
                significant_overlap(sub.src_rect, sb.rect(), 0.30)
                    && is_grown_sentence(&sub.source_text, &sb.combined_text)
            });
            if grown_in_stable {
                removed_any = true;
                continue;
            }

            let replaced_in_raw = raw_blocks.iter().any(|rb| {
                significant_overlap(sub.src_rect, rb.rect(), 0.30)
                    && !is_same_source_text(&sub.source_text, &rb.combined_text, 0.80)
            });
            if !replaced_in_raw {
                if let Some(ref f_src) = source_unchanged_fn {
                    if f_src(&sub) {
                        sub.miss_count = 0;
                        let idx = surviving.len();
                        surviving.push(sub);
                        patch_locked_indices.push(idx);
                        continue;
                    }
                }
            }

            let replaced_by_new = stable_blocks.iter().any(|sb| {
                significant_overlap(sub.src_rect, sb.rect(), 0.30)
                    && (!is_same_source_text(&sub.source_text, &sb.combined_text, 0.80)
                        || is_grown_sentence(&sub.source_text, &sb.combined_text))
            });
            if replaced_by_new {
                removed_any = true;
                continue;
            }

            sub.miss_count += 1;
            let source_changed = source_unchanged_fn
                .as_ref()
                .map(|f_src| sub.src_patch_sig.is_some() && !f_src(&sub))
                .unwrap_or(false);
            let replaced_in_raw = raw_blocks.iter().any(|rb| {
                significant_overlap(sub.src_rect, rb.rect(), 0.30)
                    && !is_same_source_text(&sub.source_text, &rb.combined_text, 0.80)
            });
            let evict_immediately =
                source_changed && (raw_blocks.is_empty() || replaced_in_raw || sub.miss_count >= 2);
            if !evict_immediately && sub.miss_count < self.miss_limit {
                surviving.push(sub);
            } else {
                removed_any = true;
            }
        }

        let mut new_blocks = Vec::new();
        for sb in stable_blocks {
            let already_displayed = surviving.iter().enumerate().any(|(idx, s)| {
                significant_overlap(s.src_rect, sb.rect(), 0.35)
                    && (patch_locked_indices.contains(&idx)
                        || (is_same_source_text(&s.source_text, &sb.combined_text, 0.80)
                            && !is_grown_sentence(&s.source_text, &sb.combined_text)))
            });
            if !already_displayed {
                new_blocks.push(sb.clone());
            }
        }

        let needs_followup_scan = removed_any || surviving.iter().any(|s| s.miss_count > 0);
        ReconcileResult {
            surviving,
            new_blocks,
            removed_any,
            needs_followup_scan,
            refreshed_indices,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blk(text: &str, left: i32, top: i32, right: i32, bottom: i32) -> DialogueBlock {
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
    fn grown_completed_sentence_replaces_truncated_subtitle() {
        let mut rec = SubtitleReconciler::new(2);
        let truncated = StickySubtitle {
            bg_patch: None,
            source_text: "しかもなんか、バラエティ".into(),
            trans: "What's more, it's a variety teddy".into(),
            src_rect: Rect {
                left: 80,
                top: 760,
                right: 520,
                bottom: 825,
            },
            pos_x: 80,
            pos_y: 760,
            font_size: 22,
            max_width: 440,
            est_height: 65,
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        let completed = blk("しかもなんか、バラエティ番組みたいな…", 80, 760, 920, 825);
        let res = rec.reconcile(
            &[truncated],
            std::slice::from_ref(&completed),
            std::slice::from_ref(&completed),
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert!(res.surviving.is_empty());
        assert_eq!(res.new_blocks, vec![completed]);
        assert!(res.removed_any);
    }

    #[test]
    fn short_strings_not_conflated_and_soft_punct_matched() {
        assert!(!is_same_source_text("行く", "行こう", 0.85));
        assert!(!is_same_source_text("本当？", "本当！", 0.85));
        assert!(is_same_source_text(
            "マヨナカテレビを見てみようか",
            "マヨナカテレビを見てみようか…",
            0.85
        ));
    }

    #[test]
    fn unmasked_peek_evicts_partial_typewriter_pill_immediately() {
        let mut rec = SubtitleReconciler::new(2);
        let partial_left = StickySubtitle {
            bg_patch: None,
            source_text: "しかもなんか、バ".into(),
            trans: "What's more, Pa".into(),
            src_rect: Rect {
                left: 60,
                top: 140,
                right: 300,
                bottom: 176,
            },
            pos_x: 60,
            pos_y: 140,
            font_size: 20,
            max_width: 240,
            est_height: 36,
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        let partial_right = StickySubtitle {
            bg_patch: None,
            source_text: "みたいな".into(),
            trans: "I want to build it".into(),
            src_rect: Rect {
                left: 640,
                top: 140,
                right: 800,
                bottom: 176,
            },
            pos_x: 640,
            pos_y: 140,
            font_size: 20,
            max_width: 160,
            est_height: 36,
            src_patch_sig: Some(vec![2; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        let full_raw = blk("しかもなんか、バラエティ番組みたいな…", 60, 140, 820, 176);
        let res = rec.reconcile(
            &[partial_left, partial_right],
            &[full_raw],
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert!(res.removed_any);
        assert!(res.surviving.is_empty());
    }

    #[test]
    fn changed_source_patch_evicts_sticky_even_with_disjoint_raw_blocks() {
        let mut rec = SubtitleReconciler::new(5);
        let sticky = StickySubtitle {
            bg_patch: None,
            source_text: "前のシーンのセリフ".into(),
            trans: "Line from previous scene".into(),
            src_rect: Rect {
                left: 80,
                top: 760,
                right: 520,
                bottom: 825,
            },
            pos_x: 80,
            pos_y: 760,
            font_size: 22,
            max_width: 440,
            est_height: 65,
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        // Disjoint new raw block in a completely different part of the screen
        let disjoint_raw = blk("新しいシーンの選択肢", 600, 120, 960, 165);
        // Scan 1: single-frame OCR drop protection keeps it for 1 frame
        let res1 = rec.reconcile(
            &[sticky],
            std::slice::from_ref(&disjoint_raw),
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| false),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert_eq!(res1.surviving.len(), 1);
        assert_eq!(res1.surviving[0].miss_count, 1);

        // Scan 2 (next scan): changed source patch evicts immediately despite miss_limit=5 and disjoint raw blocks
        let res2 = rec.reconcile(
            &res1.surviving,
            std::slice::from_ref(&disjoint_raw),
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| false),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert!(
            res2.removed_any && res2.surviving.is_empty(),
            "changed source patch must evict sticky subtitle on next scan even with disjoint raw blocks and miss_limit=5"
        );
    }

    #[test]
    fn scene_cut_gate_evicts_all_sticky_subtitles_after_consecutive_disjoint_scans() {
        let mut rec = SubtitleReconciler::new(5);
        let sub_a = StickySubtitle {
            bg_patch: None,
            source_text: "前のシーンのセリフA".into(),
            trans: "Scene 1 line A".into(),
            src_rect: Rect {
                left: 80,
                top: 760,
                right: 520,
                bottom: 825,
            },
            pos_x: 80,
            pos_y: 760,
            font_size: 22,
            max_width: 440,
            est_height: 65,
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        let sub_b = StickySubtitle {
            source_text: "前のシーンのセリフB".into(),
            trans: "Scene 1 line B".into(),
            src_rect: Rect {
                left: 80,
                top: 680,
                right: 400,
                bottom: 725,
            },
            pos_y: 680,
            est_height: 45,
            ..sub_a.clone()
        };
        let scene2_raw = blk("次のシーンの選択肢", 640, 140, 980, 188);

        // Scan 1: disjoint raw block does NOT trigger scene-cut gate yet
        let res1 = rec.reconcile(
            &[sub_a, sub_b],
            std::slice::from_ref(&scene2_raw),
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert_eq!(
            res1.surviving.len(),
            2,
            "single disjoint scan must not trigger scene-cut gate"
        );

        // Scan 2: second consecutive disjoint scan triggers scene-cut gate and evicts all at once
        let res2 = rec.reconcile(
            &res1.surviving,
            std::slice::from_ref(&scene2_raw),
            std::slice::from_ref(&scene2_raw),
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert!(
            res2.removed_any && res2.surviving.is_empty(),
            "consecutive disjoint scans must evict all sticky subtitles at once"
        );
        assert_eq!(res2.new_blocks.len(), 1);
    }

    #[test]
    fn empty_ocr_drop_resets_scene_cut_gate_streak() {
        let mut rec = SubtitleReconciler::new(5);
        let sub = StickySubtitle {
            bg_patch: None,
            source_text: "前のシーンのセリフ".into(),
            trans: "Scene 1 line".into(),
            src_rect: Rect {
                left: 80,
                top: 760,
                right: 520,
                bottom: 825,
            },
            pos_x: 80,
            pos_y: 760,
            font_size: 22,
            max_width: 440,
            est_height: 65,
            src_patch_sig: Some(vec![1; 256]),
            border_sig: None,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            surface_palette: SurfacePalette::default(),
            underlay_sig: None,
            right_tail_sig: None,
            mask_mode: crate::types::MaskMode::InkPatch,
            miss_count: 0,
        };
        let disjoint_raw = blk("一瞬のノイズ", 640, 140, 900, 180);

        let res1 = rec.reconcile(
            &[sub],
            std::slice::from_ref(&disjoint_raw),
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert_eq!(res1.surviving.len(), 1);

        let res2 = rec.reconcile(
            &res1.surviving,
            &[],
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert_eq!(res2.surviving.len(), 1);

        let res3 = rec.reconcile(
            &res2.surviving,
            std::slice::from_ref(&disjoint_raw),
            &[],
            None::<fn(&StickySubtitle) -> bool>,
            Some(|_: &StickySubtitle| true),
            None::<fn(&StickySubtitle) -> Option<Vec<u8>>>,
        );
        assert_eq!(
            res3.surviving.len(),
            1,
            "empty OCR drop must reset disjoint scan streak below SCENE_CUT_DISJOINT_SCAN_THRESHOLD ({})",
            SCENE_CUT_DISJOINT_SCAN_THRESHOLD
        );
    }
}
