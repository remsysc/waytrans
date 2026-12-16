use serde::Deserialize;

use crate::types::{DialogueBlock, OcrLine, Rect};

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
