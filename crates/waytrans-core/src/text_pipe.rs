use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Deserialize;

use crate::context::{
    ContextStore, Role, TurnRecord, DEFAULT_CONTEXT_BUDGET_CHARS,
};
use crate::layout::compute_smart_placement;
use crate::runtime::{BatchSlotTarget, TranslationBatchJob, TranslationWorker};
use crate::scene::{ContentRev, Epoch, Fence, SlotId};
use crate::translator::TranslatorService;
use crate::types::{
    DialogueBlock, MaskMode, OcrLine, OverlayItem, OverlayPresenter, Rect, RenderPlan,
    TextBlockStyle,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingDialogue {
    pub speaker: Option<String>,
    pub text: String,
    pub raw: String,
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPipeEvent {
    Dialogue(IncomingDialogue),
    IgnoredDuplicate,
    IgnoredNoise,
}

#[derive(Debug, Deserialize)]
struct HookJsonPayload {
    sentence: Option<String>,
    text: Option<String>,
    content: Option<String>,
    message: Option<String>,
    line: Option<String>,
    original: Option<String>,
    speaker: Option<String>,
    name: Option<String>,
    character: Option<String>,
    id: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct TextPipeNormalizer {
    last_key: Option<String>,
    require_cjk: bool,
}

impl Default for TextPipeNormalizer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl TextPipeNormalizer {
    pub fn new(require_cjk: bool) -> Self {
        Self {
            last_key: None,
            require_cjk,
        }
    }

    pub fn ingest(&mut self, raw_payload: &str) -> TextPipeEvent {
        let trimmed = raw_payload.trim();
        if trimmed.is_empty() {
            return TextPipeEvent::IgnoredNoise;
        }

        let (explicit_speaker, extracted_text, source_id) = parse_pipe_payload(trimmed);
        let cleaned = sanitize_hook_text(&extracted_text);
        if cleaned.is_empty() {
            return TextPipeEvent::IgnoredNoise;
        }

        if self.require_cjk
            && !contains_japanese_script(&cleaned)
            && !is_japanese_vn_interjection(&cleaned)
        {
            return TextPipeEvent::IgnoredNoise;
        }

        let (inferred_speaker, body) = match explicit_speaker {
            Some(sp) if !sp.trim().is_empty() => (Some(sp.trim().to_string()), cleaned),
            _ => split_speaker_and_dialogue(&cleaned),
        };

        let body = body.trim().to_string();
        if body.is_empty() {
            return TextPipeEvent::IgnoredNoise;
        }

        let dedup_key = match &inferred_speaker {
            Some(sp) => format!("{sp}\u{1f}{body}"),
            None => body.clone(),
        };

        if self.last_key.as_deref() == Some(dedup_key.as_str()) {
            return TextPipeEvent::IgnoredDuplicate;
        }
        self.last_key = Some(dedup_key);

        TextPipeEvent::Dialogue(IncomingDialogue {
            speaker: inferred_speaker,
            text: body,
            raw: trimmed.to_string(),
            source_id,
        })
    }

    pub fn clear_history(&mut self) {
        self.last_key = None;
    }
}

pub fn parse_pipe_payload(raw: &str) -> (Option<String>, String, Option<String>) {
    if raw.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<HookJsonPayload>(raw) {
            let text = parsed
                .sentence
                .or(parsed.text)
                .or(parsed.content)
                .or(parsed.message)
                .or(parsed.line)
                .or(parsed.original);
            if let Some(text) = text {
                let speaker = parsed.speaker.or(parsed.name).or(parsed.character);
                let id = parsed.id.map(|value| match value {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                });
                return (speaker, text, id);
            }
        }
    }
    (None, raw.to_string(), None)
}

pub fn sanitize_hook_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if matches!(ch, '\u{200B}' | '\u{FEFF}' | '\r' | '▼' | '▽' | '▶' | '▸') {
            continue;
        }
        if ch == '\n' {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            prev_space = false;
            continue;
        }
        if ch.is_whitespace() || ch == '\u{3000}' {
            if !prev_space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
            }
            prev_space = true;
            continue;
        }
        prev_space = false;
        out.push(ch);
    }
    out.trim().to_string()
}

pub fn contains_japanese_script(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x3040..=0x309F | 0x30A0..=0x30FF | 0x4E00..=0x9FFF | 0x3400..=0x4DBF
        )
    })
}

fn is_japanese_vn_interjection(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '…' | '‥' | '「' | '」' | '『' | '』' | '！' | '？'))
}

pub fn split_speaker_and_dialogue(text: &str) -> (Option<String>, String) {
    if let Some(rest) = text.strip_prefix('【') {
        if let Some(end) = rest.find('】') {
            let speaker = rest[..end].trim();
            let body = rest[end + '】'.len_utf8()..].trim();
            if !speaker.is_empty() && speaker.chars().count() <= 16 && !body.is_empty() {
                return (Some(speaker.to_string()), body.to_string());
            }
        }
    }

    if let Some(idx) = text.find('「') {
        if idx > 0 {
            let prefix = text[..idx].trim();
            let body = text[idx..].trim();
            if !prefix.is_empty()
                && prefix.chars().count() <= 16
                && !prefix.contains('\n')
                && !contains_speaker_particle(prefix)
                && body_ends_cleanly(body)
                && !body.is_empty()
            {
                return (Some(prefix.to_string()), body.to_string());
            }
        }
    }

    for sep in ['：', ':'] {
        if let Some(idx) = text.find(sep) {
            let prefix = text[..idx].trim();
            let body = text[idx + sep.len_utf8()..].trim();
            let looks_like_time = prefix
                .chars()
                .last()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false);
            let looks_like_url = text.contains("://")
                || prefix.starts_with("http")
                || prefix.starts_with("https")
                || prefix.starts_with("www");
            if !prefix.is_empty()
                && prefix.chars().count() <= 16
                && !prefix.contains('。')
                && !prefix.contains('\n')
                && !looks_like_time
                && !looks_like_url
                && !body.is_empty()
            {
                return (Some(prefix.to_string()), body.to_string());
            }
        }
    }

    (None, text.to_string())
}

fn contains_speaker_particle(prefix: &str) -> bool {
    prefix.chars().any(|c| {
        matches!(
            c,
            'は' | 'が' | 'を' | 'に' | 'で' | 'と' | 'も' | 'の' | 'へ' | '、' | '。' | '！' | '？' | '!'
        )
    })
}

fn body_ends_cleanly(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.ends_with('」') {
        return true;
    }
    trimmed
        .trim_end_matches(['。', '！', '？', '!', '?', '…'])
        .ends_with('」')
}

pub fn dialogue_to_anchored_blocks(
    incoming: &IncomingDialogue,
    viewport_w: i32,
    viewport_h: i32,
    calibrated_box: Option<Rect>,
) -> Vec<DialogueBlock> {
    let box_rect = calibrated_box.unwrap_or_else(|| {
        let margin_x = (viewport_w as f32 * 0.12).round() as i32;
        let box_h = (viewport_h as f32 * 0.20).round().max(96.0) as i32;
        let bottom_pad = (viewport_h as f32 * 0.04).round() as i32;
        let top = (viewport_h - box_h - bottom_pad).max(0);
        Rect::from_xywh(margin_x, top, (viewport_w - margin_x * 2).max(240), box_h)
    });

    let line_h = ((box_rect.height() as f32) * 0.24).round().clamp(22.0, 44.0) as i32;
    let mut blocks = Vec::new();

    if let Some(speaker) = &incoming.speaker {
        let sp_h = (line_h as f32 * 0.9).round() as i32;
        let raw_w = (speaker.chars().count() as i32) * sp_h;
        let sp_w = raw_w.clamp(1, box_rect.width().max(1)).min(box_rect.width().max(1));
        let sp_top = (box_rect.top - sp_h - 6).max(0);
        let sp_line = OcrLine {
            text: speaker.clone(),
            left: box_rect.left,
            top: sp_top,
            width: sp_w,
            height: sp_h,
            conf: 100.0,
        };
        blocks.push(DialogueBlock {
            left: sp_line.left,
            top: sp_line.top,
            right: sp_line.right(),
            bottom: sp_line.bottom(),
            combined_text: speaker.clone(),
            avg_line_height: sp_h,
            lines: vec![sp_line],
        });
    }

    let text_chars = incoming.text.chars().count().max(1) as f32;
    let estimated_lines = ((text_chars * line_h as f32 * 0.68) / box_rect.width().max(1) as f32)
        .ceil()
        .max(1.0) as i32;
    let body_h = ((line_h as f32 * 1.22) * estimated_lines as f32).round() as i32;
    let body_h = body_h.clamp(1, box_rect.height());

    let body_line = OcrLine {
        text: incoming.text.clone(),
        left: box_rect.left,
        top: box_rect.top,
        width: box_rect.width(),
        height: line_h,
        conf: 100.0,
    };
    blocks.push(DialogueBlock {
        left: box_rect.left,
        top: box_rect.top,
        right: box_rect.right,
        bottom: (box_rect.top + body_h).min(box_rect.bottom),
        combined_text: incoming.text.clone(),
        avg_line_height: line_h,
        lines: vec![body_line],
    });

    blocks
}

pub struct TextPipeSession<P> {
    overlay: P,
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
    last_plan: Option<RenderPlan>,
    current_blocks: Vec<(SlotId, DialogueBlock, String, Option<String>)>,
    expected: HashSet<SlotId>,
    collected: HashMap<SlotId, String>,
    rendered_gen: u64,
    any_failed: bool,
}

impl<P: OverlayPresenter> TextPipeSession<P> {
    pub fn new(
        overlay: P,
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

    #[allow(clippy::too_many_arguments)]
    pub fn with_worker(
        overlay: P,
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
            last_plan: None,
            current_blocks: Vec::new(),
            expected: HashSet::new(),
            collected: HashMap::new(),
            rendered_gen: 0,
            any_failed: false,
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
            self.worker.cancel_epoch(Epoch(self.scene_gen.saturating_sub(1)));
            self.expected.clear();
            self.collected.clear();
            self.current_blocks.clear();
            let plan = RenderPlan::hidden(self.scene_gen, (0, 0), Vec::new());
            let _ = self.overlay.present(plan);
        } else if let Some(plan) = self.last_plan.clone() {
            let _ = self.overlay.present(plan);
        } else {
            let plan = RenderPlan::hidden(self.scene_gen, (0, 0), Vec::new());
            let _ = self.overlay.present(plan);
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
        let classified: Vec<(String, Option<String>)> = blocks
            .iter()
            .enumerate()
            .map(|(idx, _)| {
                if has_speaker && idx == 0 {
                    ("speaker".to_string(), None)
                } else {
                    ("dialogue".to_string(), incoming.speaker.clone())
                }
            })
            .collect();
        let old_gen = self.scene_gen;
        self.scene_gen += 1;
        self.worker.cancel_epoch(Epoch(old_gen));
        self.expected.clear();
        self.collected.clear();
        self.any_failed = false;
        self.current_blocks.clear();

        let present_speakers: Vec<String> = classified
            .iter()
            .filter_map(|(_, speaker)| speaker.clone())
            .filter(|s| !s.trim().is_empty())
            .collect();
        let context_pack = self.context_store.assemble(
            &present_speakers,
            self.scene_gen,
            DEFAULT_CONTEXT_BUDGET_CHARS,
        );
        let classified_blocks: Vec<crate::vn_layout::ClassifiedBlock> = blocks
            .iter()
            .enumerate()
            .map(|(i, b)| crate::vn_layout::ClassifiedBlock {
                block: b.clone(),
                role: if has_speaker && i == 0 {
                    crate::vn_layout::BlockRole::Speaker
                } else {
                    crate::vn_layout::BlockRole::Dialogue
                },
                speaker: if has_speaker && i == 0 {
                    None
                } else {
                    incoming.speaker.clone()
                },
            })
            .collect();
        let mut targets = Vec::with_capacity(blocks.len());
        for (idx, block) in blocks.iter().enumerate() {
            let slot_id = SlotId(idx as u64 + 1);
            let (role_name, speaker) = classified[idx].clone();
            let role = classified_blocks[idx].role;
            let fence = Fence {
                epoch: Epoch(self.scene_gen),
                slot_id,
                content_rev: ContentRev(self.scene_gen),
            };
            self.current_blocks
                .push((slot_id, block.clone(), role_name, speaker));
            self.expected.insert(slot_id);
            targets.push(BatchSlotTarget {
                fence,
                block: block.clone(),
                role,
                target_idx: idx,
            });
        }
        self.worker.submit_batch(TranslationBatchJob {
            context_blocks: blocks,
            classified_blocks,
            context_pack: Some(Arc::clone(&context_pack)),
            viewport_height: self.mon_h as i32,
            source_lang: self.source_lang.clone(),
            target_lang: self.target_lang.clone(),
            proved_speaker_slot: false,
            targets,
        });
        true
    }

    pub fn poll_render(&mut self) -> bool {
        let epoch = Epoch(self.scene_gen);
        for result in self.worker.drain() {
            if result.fence.epoch != epoch || self.paused {
                continue;
            }
            self.expected.remove(&result.fence.slot_id);
            if let Some(translation) = result.translation {
                let trimmed = translation.trim().to_string();
                if !trimmed.is_empty() {
                    self.collected.insert(result.fence.slot_id, trimmed);
                } else {
                    self.any_failed = true;
                }
            } else {
                self.any_failed = true;
            }
        }
        if self.paused || self.rendered_gen == self.scene_gen || self.scene_gen == 0 {
            return false;
        }
        if !self.expected.is_empty() {
            return false;
        }
        self.rendered_gen = self.scene_gen;
        let mut items = Vec::with_capacity(self.current_blocks.len());
        let mut obstacles = Vec::with_capacity(self.current_blocks.len());
        let mut turns = Vec::new();
        for (slot_id, block, role_name, speaker) in self.current_blocks.clone() {
            let Some(translation) = self.collected.get(&slot_id).cloned() else {
                continue;
            };
            let trimmed = translation.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (pos_x, pos_y, font_size, max_width, est_height) = compute_smart_placement(
                &block,
                trimmed,
                self.mon_w as i32,
                self.mon_h as i32,
                (0, 0),
            );
            obstacles.push(block.rect());
            let style = TextBlockStyle {
                bg_rgba: [14, 15, 22, 238],
                bg_gradient: None,
                fg_rgb: Some([245, 246, 250]),
                outline_rgba: None,
                surface_rect: Some(block.rect()),
                ink_rect: None,
                centered_in_surface: false,
                busy_background: false,
            };
            items.push(OverlayItem {
                bg_patch: None,
                pos_x,
                pos_y,
                font_size,
                max_width,
                est_height,
                actual_w: max_width,
                trans: trimmed.to_string(),
                src_left_mon: block.left,
                src_w: block.width(),
                src_top_mon: block.top,
                src_bottom_mon: block.bottom,
                bg_rgba: Some([14, 15, 22, 238]),
                bg_gradient: None,
                text_style: Some(style),
                mask_mode: MaskMode::OpaqueFill,
                is_speaker: role_name == "speaker",
            });
            turns.push(TurnRecord {
                scene_gen: self.scene_gen,
                speaker: speaker.filter(|s| !s.trim().is_empty()),
                role: Role::from_role_str(&role_name),
                source: block.combined_text.trim().to_string(),
                translation: trimmed.to_string(),
            });
        }
        self.context_store.observe(turns);
        let plan = RenderPlan::visible(
            self.scene_gen,
            items.clone(),
            obstacles,
            (0, 0),
            Vec::new(),
        );
        self.last_plan = Some(plan.clone());
        let _ = self.overlay.present(plan);
        let rendered = !items.is_empty();
        if rendered && !self.any_failed {
            if let Some(ref translator) = self.translator {
                translator.save_persistent_cache();
            }
        }
        rendered
    }

    pub fn dismiss(&mut self) {
        let old_gen = self.scene_gen;
        self.scene_gen += 1;
        self.worker.cancel_epoch(Epoch(old_gen));
        self.expected.clear();
        self.collected.clear();
        self.current_blocks.clear();
        let plan = RenderPlan::visible(self.scene_gen, Vec::new(), Vec::new(), (0, 0), Vec::new());
        self.last_plan = Some(plan.clone());
        let _ = self.overlay.present(plan);
    }

    pub fn shutdown(&mut self) {
        self.worker.signal_shutdown();
        self.overlay.shutdown();
    }
}
