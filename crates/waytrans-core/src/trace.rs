use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::types::{OverlayItem, Rect};

pub fn hash_text(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceItemSummary {
    pub rect: Rect,
    pub translation_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRelationSummary {
    pub relation: String,
    pub slot_id: Option<u64>,
    pub source_hash: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceEventKind {
    OcrObserved {
        epoch: u64,
        block_count: usize,
        relations: Vec<TraceRelationSummary>,
    },
    TranslationRequested {
        epoch: u64,
        slot_id: u64,
        content_rev: u64,
        source_hash: String,
        rect: Rect,
    },
    TranslationCompleted {
        epoch: u64,
        slot_id: u64,
        content_rev: u64,
        translation_hash: String,
    },
    SlotEvicted {
        epoch: u64,
        slot_id: u64,
        group_id: Option<u64>,
        reason: String,
    },
    PlanEmitted {
        epoch: u64,
        visible: bool,
        paused: bool,
        hidden_for_occlusion: bool,
        occluding_count: usize,
        items: Vec<TraceItemSummary>,
    },
    OverlayCommit {
        epoch: u64,
        visible: bool,
        buffer_slot: usize,
        occluding_count: usize,
        items: Vec<TraceItemSummary>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRecord {
    pub ts_ms: u64,
    #[serde(flatten)]
    pub event: TraceEventKind,
}

pub struct TraceLogger {
    writer: Mutex<BufWriter<File>>,
}

impl TraceLogger {
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("WAYTRANS_TRACE").ok()?;
        let path = raw.trim();
        if path.is_empty() {
            return None;
        }
        match Self::open(path) {
            Ok(logger) => Some(logger),
            Err(err) => {
                tracing::warn!("Failed to open trace file {path}: {err}");
                None
            }
        }
    }

    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            writer: Mutex::new(BufWriter::new(file)),
        })
    }

    pub fn record(&self, event: TraceEventKind) {
        let record = TraceRecord {
            ts_ms: now_ms(),
            event,
        };
        if let Ok(mut line) = serde_json::to_string(&record) {
            line.push('\n');
            if let Ok(mut writer) = self.writer.lock() {
                let _ = writer.write_all(line.as_bytes());
                let _ = writer.flush();
            }
        }
    }
}

pub fn item_summaries(items: &[OverlayItem]) -> Vec<TraceItemSummary> {
    items
        .iter()
        .map(|item| TraceItemSummary {
            rect: Rect {
                left: item.src_left_mon,
                top: item.src_top_mon,
                right: item.src_left_mon + item.src_w,
                bottom: item.src_bottom_mon,
            },
            translation_hash: hash_text(&item.trans),
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    use crate::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
    use crate::scene::{ObservedBlock, PresentationStyle};
    use crate::types::{DialogueBlock, MaskMode, OcrLine};
    use crate::vn_layout::BlockRole;

    fn temp_trace_path() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "waytrans-trace-{}-{}.jsonl",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn hash_text_is_deterministic_fnv1a_hex() {
        assert_eq!(hash_text(""), "cbf29ce484222325");
        assert_eq!(hash_text("hello"), "a430d84680aabd0b");
        let hash = hash_text("こんにちは");
        assert_eq!(hash, hash_text("こんにちは"));
        assert_eq!(hash.len(), 16);
        assert!(hash
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(hash_text("a"), hash_text("b"));
    }

    #[test]
    fn trace_logger_writes_valid_flattened_jsonl() {
        let path = temp_trace_path();
        let logger = TraceLogger::open(&path).unwrap();
        let rect = Rect::from_xywh(10, 20, 300, 60);
        logger.record(TraceEventKind::OcrObserved {
            epoch: 1,
            block_count: 2,
            relations: vec![TraceRelationSummary {
                relation: "FragmentOf".to_string(),
                slot_id: Some(4),
                source_hash: hash_text("source"),
                rect,
            }],
        });
        logger.record(TraceEventKind::OverlayCommit {
            epoch: 1,
            visible: true,
            buffer_slot: 1,
            occluding_count: 0,
            items: vec![TraceItemSummary {
                rect,
                translation_hash: hash_text("target"),
            }],
        });
        drop(logger);
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["kind"], "ocr_observed");
        assert!(first["ts_ms"].is_u64());
        assert_eq!(first["epoch"], 1);
        assert_eq!(first["block_count"], 2);
        assert_eq!(first["relations"][0]["relation"], "FragmentOf");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["kind"], "overlay_commit");
        assert_eq!(second["buffer_slot"], 1);
        assert_eq!(second["items"][0]["translation_hash"], hash_text("target"));
        let parsed: TraceRecord = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(parsed.event, TraceEventKind::OverlayCommit {
            epoch: 1,
            visible: true,
            buffer_slot: 1,
            occluding_count: 0,
            items: vec![TraceItemSummary {
                rect,
                translation_hash: hash_text("target"),
            }],
        });
    }

    #[test]
    fn trace_events_never_contain_raw_text_or_forbidden_keys() {
        let path = temp_trace_path();
        let logger = TraceLogger::open(&path).unwrap();
        let source = "秘密の台詞です";
        let translation = "Secret dialogue line";
        let source_hash = hash_text(source);
        let translation_hash = hash_text(translation);
        let rect = Rect::from_xywh(10, 20, 300, 60);
        let events = vec![
            TraceEventKind::OcrObserved {
                epoch: 2,
                block_count: 1,
                relations: vec![TraceRelationSummary {
                    relation: "FragmentOf".to_string(),
                    slot_id: Some(7),
                    source_hash: source_hash.clone(),
                    rect,
                }],
            },
            TraceEventKind::TranslationRequested {
                epoch: 2,
                slot_id: 7,
                content_rev: 3,
                source_hash: source_hash.clone(),
                rect,
            },
            TraceEventKind::TranslationCompleted {
                epoch: 2,
                slot_id: 7,
                content_rev: 3,
                translation_hash: translation_hash.clone(),
            },
            TraceEventKind::SlotEvicted {
                epoch: 2,
                slot_id: 7,
                group_id: Some(1),
                reason: "absence".to_string(),
            },
            TraceEventKind::PlanEmitted {
                epoch: 2,
                visible: true,
                paused: false,
                hidden_for_occlusion: false,
                occluding_count: 0,
                items: vec![TraceItemSummary {
                    rect,
                    translation_hash: translation_hash.clone(),
                }],
            },
            TraceEventKind::OverlayCommit {
                epoch: 2,
                visible: true,
                buffer_slot: 0,
                occluding_count: 0,
                items: vec![TraceItemSummary {
                    rect,
                    translation_hash: translation_hash.clone(),
                }],
            },
        ];
        for event in events {
            logger.record(event);
        }
        drop(logger);
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!raw.contains(source));
        assert!(!raw.contains(translation));
        for key in ["\"text\"", "\"raw_text\"", "\"translation\"", "\"source\""] {
            assert!(!raw.contains(key));
        }
        for line in raw.lines() {
            let _parsed: TraceRecord = serde_json::from_str(line).unwrap();
        }
    }

    #[test]
    fn engine_trace_jsonl_is_hash_only_and_parses_cleanly() {
        let now = Instant::now();
        let raw_source = "こんにちは世界";
        let raw_fragment = "こんにちは";
        let raw_translation = "Hello from the trace test";
        let config = EngineConfig {
            source_lang: "ja".to_string(),
            target_lang: "en".to_string(),
            occlusion_mode: crate::types::OcclusionMode::Clip,
            absence_threshold: 2,
            choice_absence_threshold: 2,
            retry_backoff: std::time::Duration::from_millis(750),
            scan_offset: (0, 0),
            scan_w: 800,
            scan_h: 600,
            mon_w: 1920,
            mon_h: 1080,
        };
        let mut engine = SceneEngine::new(config);
        engine.set_trace_enabled(true);
        let make_block = |text: &str, w: i32| DialogueBlock {
            lines: vec![OcrLine {
                text: text.to_string(),
                left: 100,
                top: 400,
                width: w,
                height: 60,
                conf: 95.0,
            }],
            left: 100,
            top: 400,
            right: 100 + w,
            bottom: 460,
            combined_text: text.to_string(),
            avg_line_height: 60,
        };
        let style = PresentationStyle {
            bg_rgba: Some([10, 10, 10, 238]),
            mask_mode: MaskMode::InkPatch,
            ..Default::default()
        };
        let effects = engine.step(
            EngineEvent::OcrObserved {
                epoch: engine.epoch(),
                blocks: vec![ObservedBlock {
                    block: make_block(raw_source, 300),
                    role: BlockRole::Dialogue,
                    style: style.clone(),
                }],
                viewport_w: 800,
                viewport_h: 600,
            },
            now,
        );
        let fence = effects
            .iter()
            .find_map(|effect| match effect {
                EngineEffect::RequestTranslation(req) => Some(req.fence),
                _ => None,
            })
            .unwrap();
        engine.step(
            EngineEvent::TranslationCompleted {
                fence,
                translation: raw_translation.to_string(),
                speaker: None,
            },
            now,
        );
        engine.step(
            EngineEvent::OcrObserved {
                epoch: engine.epoch(),
                blocks: vec![ObservedBlock {
                    block: make_block(raw_fragment, 180),
                    role: BlockRole::Dialogue,
                    style,
                }],
                viewport_w: 800,
                viewport_h: 600,
            },
            now,
        );
        let events = engine.drain_trace();
        assert!(events.iter().any(|event| matches!(
            event,
            TraceEventKind::TranslationRequested { source_hash, .. }
                if *source_hash == hash_text(raw_source)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            TraceEventKind::TranslationCompleted { translation_hash, .. }
                if *translation_hash == hash_text(raw_translation)
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            TraceEventKind::OcrObserved { relations, .. }
                if relations.iter().any(|rel| rel.relation == "FragmentOf")
        )));
        let path = temp_trace_path();
        let logger = TraceLogger::open(&path).unwrap();
        for event in events {
            logger.record(event);
        }
        drop(logger);
        let raw = std::fs::read_to_string(&path).unwrap();
        if let Some(out) = std::env::var_os("WAYTRANS_TRACE_FIXTURE_OUT") {
            std::fs::copy(&path, PathBuf::from(out)).unwrap();
        }
        std::fs::remove_file(&path).unwrap();
        assert!(!raw.contains(raw_source));
        assert!(!raw.contains(raw_fragment));
        assert!(!raw.contains(raw_translation));
        assert!(raw.contains("translation_hash"));
        assert!(raw.contains("source_hash"));
        let mut kinds = Vec::new();
        for line in raw.lines() {
            let record: TraceRecord = serde_json::from_str(line).unwrap();
            kinds.push(match record.event {
                TraceEventKind::OcrObserved { .. } => "ocr_observed",
                TraceEventKind::TranslationRequested { .. } => "translation_requested",
                TraceEventKind::TranslationCompleted { .. } => "translation_completed",
                TraceEventKind::SlotEvicted { .. } => "slot_evicted",
                TraceEventKind::PlanEmitted { .. } => "plan_emitted",
                TraceEventKind::OverlayCommit { .. } => "overlay_commit",
            });
        }
        assert!(kinds.contains(&"ocr_observed"));
        assert!(kinds.contains(&"translation_requested"));
        assert!(kinds.contains(&"translation_completed"));
        assert!(kinds.contains(&"plan_emitted"));
    }
}
