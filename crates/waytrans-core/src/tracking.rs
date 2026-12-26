use std::sync::Arc;

use once_cell::sync::Lazy;
use regex::Regex;

use crate::appearance::relative_luminance;
use crate::diff::border_ring_matches;
use crate::types::{
    significant_overlap, BackgroundGradient, BackgroundPatch, DialogueBlock, MaskMode, Rect,
    TextBlockStyle,
};

static SOFT_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[…・.。、\s]+|[…・.。、\s]+$").expect("valid regex"));
static ALL_SOFT_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[…・.。、\s]+").expect("valid regex"));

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

fn normalize_fragment_text(s: &str) -> String {
    let trimmed = s.trim();
    let compact = ALL_SOFT_PUNCT_RE.replace_all(trimmed, "");
    if compact.is_empty() {
        trimmed.to_string()
    } else {
        compact.into_owned()
    }
}

/// True when `fragment` looks like a truncated OCR fragment of the longer `source` line
/// occupying the same row inside the source box (for example low-contrast OCR recovering
/// only the leftmost prefix of a dimmed dialogue line). Internal whitespace and soft
/// punctuation are ignored because low-contrast OCR often drops or adds them inside a line.
pub fn is_ocr_fragment_of_source(
    source: &str,
    fragment: &str,
    fragment_rect: Rect,
    source_rect: Rect,
) -> bool {
    let source_clean = normalize_fragment_text(source);
    let fragment_clean = normalize_fragment_text(fragment);
    let fragment_len = fragment_clean.chars().count();
    let source_len = source_clean.chars().count();
    if fragment_len < 2 || fragment_len >= source_len {
        return false;
    }
    if !source_clean.contains(&fragment_clean) {
        return false;
    }
    let vert_overlap =
        source_rect.bottom.min(fragment_rect.bottom) - source_rect.top.max(fragment_rect.top);
    let min_h = source_rect.height().min(fragment_rect.height()).max(1);
    if vert_overlap * 100 < min_h * 35 {
        return false;
    }
    fragment_rect.left >= source_rect.left - 24
        && fragment_rect.right <= source_rect.right + 32
        && fragment_rect.width() <= source_rect.width() + 16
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

/// True when an OCR bbox moved or resized beyond small per-frame jitter.
pub fn rect_geometry_changed(old: Rect, new: Rect) -> bool {
    const TOLERANCE_PX: i32 = 8;
    (new.left - old.left).abs() > TOLERANCE_PX
        || (new.top - old.top).abs() > TOLERANCE_PX
        || (new.right - old.right).abs() > TOLERANCE_PX
        || (new.bottom - old.bottom).abs() > TOLERANCE_PX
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

    pub fn record(
        &mut self,
        border_sig: Vec<u8>,
        bg_patch: Option<Arc<BackgroundPatch>>,
        bg_rgba: Option<[u8; 4]>,
        bg_gradient: Option<BackgroundGradient>,
        text_style: Option<TextBlockStyle>,
    ) {
        self.insert(SurfaceSample {
            polarity: SurfacePolarity::from_bg_rgba(bg_rgba),
            border_sig,
            bg_patch,
            bg_rgba,
            bg_gradient,
            text_style,
        });
    }

    pub fn match_live(&self, live_border_sig: &[u8]) -> Option<&SurfaceSample> {
        for candidate in [self.dark.as_ref(), self.light.as_ref()]
            .into_iter()
            .flatten()
        {
            if border_ring_matches(&candidate.border_sig, live_border_sig) {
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

impl StickySubtitle {
    pub fn apply_surface_sample(&mut self, sample: SurfaceSample) {
        self.bg_patch = sample.bg_patch;
        self.bg_rgba = sample.bg_rgba;
        self.bg_gradient = sample.bg_gradient;
        self.text_style = sample.text_style;
        self.border_sig = Some(sample.border_sig);
    }
}

#[derive(Debug, Clone, Default)]
pub struct StickyEvidence {
    pub inplace_unchanged: bool,
    pub source_unchanged: Option<bool>,
    pub source_luma_only: bool,
    /// The subtitle surface changed polarity (for example a highlighted choice pill
    /// becoming unhighlighted) while its source text stayed the same. OCR on the
    /// refreshed surface may miss or misread the inverted pill, so the reconciler must
    /// preserve the cached translation and let the surface refresh handle the new style.
    pub surface_only_change: bool,
    pub refreshed_patch_sig: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct FrameEvidence {
    pub sticky: Vec<StickyEvidence>,
}

impl FrameEvidence {
    pub fn with_source_unchanged(count: usize, unchanged: bool) -> Self {
        Self {
            sticky: (0..count)
                .map(|_| StickyEvidence {
                    inplace_unchanged: false,
                    source_unchanged: Some(unchanged),
                    source_luma_only: false,
                    surface_only_change: false,
                    refreshed_patch_sig: None,
                })
                .collect(),
        }
    }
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

    pub fn reconcile(
        &mut self,
        sticky_subtitles: &[StickySubtitle],
        raw_blocks: &[DialogueBlock],
        stable_blocks: &[DialogueBlock],
        evidence: &FrameEvidence,
    ) -> ReconcileResult {
        let any_sticky_inplace = evidence.sticky.iter().any(|e| e.inplace_unchanged);
        let any_sticky_luma_only = evidence.sticky.iter().any(|e| e.source_luma_only);
        let all_raw_disjoint = !sticky_subtitles.is_empty()
            && !raw_blocks.is_empty()
            && !any_sticky_inplace
            && !any_sticky_luma_only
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

        for (i, sub_orig) in sticky_subtitles.iter().enumerate() {
            let ev = evidence.sticky.get(i);
            let inplace_unchanged = ev.is_some_and(|e| e.inplace_unchanged);
            let source_unchanged = ev.and_then(|e| e.source_unchanged);
            let source_luma_only = ev.is_some_and(|e| e.source_luma_only);
            let surface_only_change = ev.is_some_and(|e| e.surface_only_change);
            let refreshed_patch_sig = ev.and_then(|e| e.refreshed_patch_sig.as_ref());
            let mut sub = sub_orig.clone();
            let is_partial_fragment = |rb: &DialogueBlock| {
                is_ocr_fragment_of_source(
                    &sub.source_text,
                    &rb.combined_text,
                    rb.rect(),
                    sub.src_rect,
                )
            };

            if surface_only_change {
                sub.miss_count = 0;
                if let Some(sig) = refreshed_patch_sig {
                    sub.src_patch_sig = Some(sig.clone());
                }
                let idx = surviving.len();
                surviving.push(sub);
                patch_locked_indices.push(idx);
                refreshed_indices.push(idx);
                continue;
            }

            let extended_in_raw = raw_blocks.iter().any(|rb| {
                same_row_superset(sub.src_rect, rb.rect(), &sub.source_text, &rb.combined_text)
            });
            if extended_in_raw {
                removed_any = true;
                continue;
            }

            if inplace_unchanged {
                let conflicting_raw = raw_blocks.iter().any(|rb| {
                    significant_overlap(sub.src_rect, rb.rect(), 0.35)
                        && !is_same_source_text(&sub.source_text, &rb.combined_text, 0.80)
                        && !is_partial_fragment(rb)
                });
                if !conflicting_raw {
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
                if rect_geometry_changed(sub.src_rect, new_rect) {
                    sub.src_rect = new_rect;
                    refreshed = true;
                }
                if let (Some(src_ok), Some(sig)) = (source_unchanged, refreshed_patch_sig) {
                    if refreshed || !src_ok || source_luma_only {
                        sub.src_patch_sig = Some(sig.clone());
                        refreshed = true;
                    }
                }
                if source_luma_only {
                    refreshed = true;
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
                    && !is_partial_fragment(rb)
            });
            let partial_fragment_in_raw = raw_blocks.iter().any(|rb| is_partial_fragment(rb));
            if !replaced_in_raw && (source_unchanged == Some(true) || partial_fragment_in_raw) {
                sub.miss_count = 0;
                if source_luma_only || partial_fragment_in_raw {
                    if let Some(sig) = refreshed_patch_sig {
                        sub.src_patch_sig = Some(sig.clone());
                    }
                }
                let idx = surviving.len();
                if source_luma_only {
                    refreshed_indices.push(idx);
                }
                surviving.push(sub);
                patch_locked_indices.push(idx);
                continue;
            }

            let replaced_by_new = stable_blocks.iter().any(|sb| {
                significant_overlap(sub.src_rect, sb.rect(), 0.30)
                    && (!is_same_source_text(&sub.source_text, &sb.combined_text, 0.80)
                        || is_grown_sentence(&sub.source_text, &sb.combined_text))
                    && !is_partial_fragment(sb)
            });
            if replaced_by_new {
                removed_any = true;
                continue;
            }

            sub.miss_count += 1;
            let source_changed = sub.src_patch_sig.is_some() && source_unchanged == Some(false);
            let replaced_in_raw = raw_blocks.iter().any(|rb| {
                significant_overlap(sub.src_rect, rb.rect(), 0.30)
                    && !is_same_source_text(&sub.source_text, &rb.combined_text, 0.80)
                    && !is_partial_fragment(rb)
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
                            && !is_grown_sentence(&s.source_text, &sb.combined_text))
                        || is_ocr_fragment_of_source(
                            &s.source_text,
                            &sb.combined_text,
                            sb.rect(),
                            s.src_rect,
                        ))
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
            &FrameEvidence::with_source_unchanged(1, true),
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
            &FrameEvidence::with_source_unchanged(2, true),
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
            &FrameEvidence::with_source_unchanged(1, false),
        );
        assert_eq!(res1.surviving.len(), 1);
        assert_eq!(res1.surviving[0].miss_count, 1);

        // Scan 2 (next scan): changed source patch evicts immediately despite miss_limit=5 and disjoint raw blocks
        let res2 = rec.reconcile(
            &res1.surviving,
            std::slice::from_ref(&disjoint_raw),
            &[],
            &FrameEvidence::with_source_unchanged(res1.surviving.len(), false),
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
            &FrameEvidence::with_source_unchanged(2, true),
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
            &FrameEvidence::with_source_unchanged(res1.surviving.len(), true),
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
            &FrameEvidence::with_source_unchanged(1, true),
        );
        assert_eq!(res1.surviving.len(), 1);

        let res2 = rec.reconcile(
            &res1.surviving,
            &[],
            &[],
            &FrameEvidence::with_source_unchanged(res1.surviving.len(), true),
        );
        assert_eq!(res2.surviving.len(), 1);

        let res3 = rec.reconcile(
            &res2.surviving,
            std::slice::from_ref(&disjoint_raw),
            &[],
            &FrameEvidence::with_source_unchanged(res2.surviving.len(), true),
        );
        assert_eq!(
            res3.surviving.len(),
            1,
            "empty OCR drop must reset disjoint scan streak below SCENE_CUT_DISJOINT_SCAN_THRESHOLD ({})",
            SCENE_CUT_DISJOINT_SCAN_THRESHOLD
        );
    }

    #[test]
    fn reconcile_ignores_small_same_text_bbox_jitter_but_accepts_material_shift() {
        let sticky = StickySubtitle {
            bg_patch: None,
            source_text: "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…".into(),
            trans: "I thought it would be tougher.".into(),
            src_rect: Rect {
                left: 300,
                top: 230,
                right: 900,
                bottom: 280,
            },
            pos_x: 300,
            pos_y: 230,
            font_size: 22,
            max_width: 600,
            est_height: 50,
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
        let jittered = blk(
            "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…",
            304,
            226,
            896,
            276,
        );

        let mut rec = SubtitleReconciler::new(2);
        let res = rec.reconcile(
            &[sticky.clone()],
            std::slice::from_ref(&jittered),
            std::slice::from_ref(&jittered),
            &FrameEvidence::with_source_unchanged(1, true),
        );
        assert_eq!(res.surviving.len(), 1);
        assert_eq!(
            res.surviving[0].src_rect, sticky.src_rect,
            "4px same-text OCR jitter must not move the sticky source rect"
        );
        assert!(
            res.refreshed_indices.is_empty(),
            "4px same-text OCR jitter must not request a refresh/re-placement: {:?}",
            res.refreshed_indices
        );

        let moved = blk(
            "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…",
            330,
            250,
            930,
            300,
        );
        let res2 = rec.reconcile(
            &res.surviving,
            std::slice::from_ref(&moved),
            std::slice::from_ref(&moved),
            &FrameEvidence::with_source_unchanged(1, true),
        );
        assert_eq!(res2.surviving.len(), 1);
        assert_eq!(
            res2.surviving[0].src_rect,
            moved.rect(),
            "material 30px box relocation must still update src_rect"
        );
        assert_eq!(res2.refreshed_indices, vec![0]);
    }
}
