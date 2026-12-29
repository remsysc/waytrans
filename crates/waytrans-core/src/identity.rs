use once_cell::sync::Lazy;
use regex::Regex;

use crate::scene::{ObservedBlock, SceneSlot, SlotId};
use crate::types::{boxes_overlap, significant_overlap, DialogueBlock, Rect};

static SOFT_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[…・.。、\s]+|[…・.。、\s]+$").expect("valid regex"));
static ALL_SOFT_PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[…・.。、\s]+").expect("valid regex"));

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

pub fn normalize_source_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clean_soft_punct(&collapsed).to_lowercase()
}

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
    let text_matches = source_clean.contains(&fragment_clean)
        || (source.contains('\n')
            && fragment_len >= 5
            && source.lines().any(|line| {
                let line_clean = normalize_fragment_text(line);
                line_clean.chars().count() >= 5 && text_similarity(&line_clean, &fragment_clean) >= 0.80
            }));
    if !text_matches {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservationRelation {
    Same(SlotId),
    Extends(SlotId),
    FragmentOf(SlotId),
    Replaces(SlotId),
    Unrelated,
}

fn overlap_area(a: Rect, b: Rect) -> i64 {
    let iw = a.right.min(b.right) - a.left.max(b.left);
    let ih = a.bottom.min(b.bottom) - a.top.max(b.top);
    if iw <= 0 || ih <= 0 {
        0
    } else {
        iw as i64 * ih as i64
    }
}

fn same_row_overlap(a: Rect, b: Rect) -> bool {
    let vert_overlap = a.bottom.min(b.bottom) - a.top.max(b.top);
    let min_h = a.height().min(b.height()).max(1);
    vert_overlap * 100 >= min_h * 35
}

fn spatial_match(slot_rect: Rect, obs_rect: Rect) -> bool {
    significant_overlap(slot_rect, obs_rect, 0.4)
        || (boxes_overlap(slot_rect, obs_rect, 16)
            && (obs_rect.left - slot_rect.left).abs() <= 32
            && (obs_rect.top - slot_rect.top).abs() <= 24)
}

fn slot_candidate_texts(slot: &SceneSlot) -> [Option<&str>; 2] {
    match &slot.content {
        crate::scene::SlotContent::Replacing { displayed, incoming } => [
            Some(incoming.source.raw_text.as_str()),
            Some(displayed.source.raw_text.as_str()),
        ],
        crate::scene::SlotContent::Stable(displayed) => {
            [Some(displayed.source.raw_text.as_str()), None]
        }
        crate::scene::SlotContent::Empty {
            pending: Some(pending),
        } => [Some(pending.source.raw_text.as_str()), None],
        crate::scene::SlotContent::Failed { source, .. } => [Some(source.raw_text.as_str()), None],
        crate::scene::SlotContent::Empty { pending: None } => [None, None],
    }
}

fn slot_active_text(slot: &SceneSlot) -> Option<&str> {
    slot_candidate_texts(slot)[0]
}

pub fn classify_observation(obs: &ObservedBlock, slots: &[SceneSlot]) -> ObservationRelation {
    let obs_text = obs.block.combined_text.as_str();
    let obs_rect = obs.block.rect();

    let mut best_same: Option<(i64, SlotId)> = None;
    for slot in slots {
        let texts = slot_candidate_texts(slot);
        let matched_same = texts
            .into_iter()
            .flatten()
            .any(|slot_text| {
                is_same_source_text(slot_text, obs_text, 0.85)
                    && !is_grown_sentence(slot_text, obs_text)
            });
        if matched_same && spatial_match(slot.rect, obs_rect) {
            let area = overlap_area(slot.rect, obs_rect);
            if best_same.map_or(true, |(best, _)| area > best) {
                best_same = Some((area, slot.id));
            }
        }
    }
    if let Some((_, id)) = best_same {
        return ObservationRelation::Same(id);
    }

    let mut best_fragment: Option<(i64, SlotId)> = None;
    for slot in slots {
        let texts = slot_candidate_texts(slot);
        let matched_fragment = texts
            .into_iter()
            .flatten()
            .any(|slot_text| is_ocr_fragment_of_source(slot_text, obs_text, obs_rect, slot.rect));
        if matched_fragment {
            let area = overlap_area(slot.rect, obs_rect);
            if best_fragment.map_or(true, |(best, _)| area > best) {
                best_fragment = Some((area, slot.id));
            }
        }
    }
    if let Some((_, id)) = best_fragment {
        return ObservationRelation::FragmentOf(id);
    }

    let mut best_extends: Option<(i64, SlotId)> = None;
    for slot in slots {
        let Some(slot_text) = slot_active_text(slot) else {
            continue;
        };
        let extends = same_row_superset(slot.rect, obs_rect, slot_text, obs_text)
            || (is_grown_sentence(slot_text, obs_text) && same_row_overlap(slot.rect, obs_rect));
        if extends {
            let area = overlap_area(slot.rect, obs_rect);
            if best_extends.map_or(true, |(best, _)| area > best) {
                best_extends = Some((area, slot.id));
            }
        }
    }
    if let Some((_, id)) = best_extends {
        return ObservationRelation::Extends(id);
    }

    let mut best_replaces: Option<(i64, SlotId)> = None;
    for slot in slots {
        let Some(slot_text) = slot_active_text(slot) else {
            continue;
        };
        if is_same_source_text(slot_text, obs_text, 0.85) {
            continue;
        }
        if spatial_match(slot.rect, obs_rect) {
            let area = overlap_area(slot.rect, obs_rect);
            if best_replaces.map_or(true, |(best, _)| area > best) {
                best_replaces = Some((area, slot.id));
            }
        }
    }
    if let Some((_, id)) = best_replaces {
        return ObservationRelation::Replaces(id);
    }

    ObservationRelation::Unrelated
}
