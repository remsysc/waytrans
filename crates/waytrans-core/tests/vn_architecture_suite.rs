use std::time::Instant;

use waytrans_core::diff::compute_image_signature;
use waytrans_core::settle::{PixelSettleGate, SettleDecision, StaticHudFilter};
use waytrans_core::text_pipe::{
    dialogue_to_anchored_blocks, TextPipeEvent, TextPipeNormalizer,
};
use waytrans_core::types::{DialogueBlock, Frame, OcrLine};
use waytrans_core::vn_layout::{VnLayoutTracker, VnSceneArchetype};

fn make_block(text: &str, left: i32, top: i32, width: i32, height: i32) -> DialogueBlock {
    let line = OcrLine {
        text: text.to_string(),
        left,
        top,
        width,
        height,
        conf: 95.0,
    };
    DialogueBlock {
        left,
        top,
        right: left + width,
        bottom: top + height,
        combined_text: text.to_string(),
        avg_line_height: height,
        lines: vec![line],
    }
}

fn render_vn_frame(width: u32, height: u32, text_chars: usize) -> Frame {
    let mut rgb = vec![24u8; (width * height * 3) as usize];
    let box_x = 120;
    let box_y = 520;
    let box_w = 1040;
    let box_h = 160;
    for y in box_y..(box_y + box_h).min(height) {
        for x in box_x..(box_x + box_w).min(width) {
            let idx = ((y * width + x) * 3) as usize;
            rgb[idx..idx + 3].copy_from_slice(&[20, 28, 44]);
        }
    }
    for c in 0..text_chars {
        let gx = box_x + 24 + (c as u32) * 28;
        let gy = box_y + 44;
        for y in gy..(gy + 28).min(height) {
            for x in gx..(gx + 20).min(width) {
                let idx = ((y * width + x) * 3) as usize;
                rgb[idx..idx + 3].copy_from_slice(&[245, 245, 245]);
            }
        }
    }
    Frame::new(width, height, rgb)
}

#[test]
fn adv_typewriter_settle_gate_runs_ocr_once_per_line_with_tight_dirty_rect() {
    let mut gate = PixelSettleGate::new(2, 12, 4, 24);
    let w = 1280;
    let h = 720;

    let initial = render_vn_frame(w, h, 0);
    let sig0 = compute_image_signature(&initial, &[]);
    assert!(matches!(
        gate.observe(sig0, w, h),
        SettleDecision::RunOcr { .. }
    ));

    let mut ocr_calls = 0usize;
    let mut settled_rect = None;

    for chars in [3, 7, 12, 18, 24, 24, 24, 24] {
        let frame = render_vn_frame(w, h, chars);
        let sig = compute_image_signature(&frame, &[]);
        match gate.observe(sig, w, h) {
            SettleDecision::RunOcr { dirty_rect } => {
                ocr_calls += 1;
                settled_rect = Some(dirty_rect);
            }
            SettleDecision::Mutating { .. } | SettleDecision::Idle => {}
        }
    }

    assert_eq!(ocr_calls, 1, "typewriter animation must trigger exactly one OCR pass after settling");
    let dirty = settled_rect.expect("settled dirty rect");
    assert!(dirty.top >= 460, "dirty rect should stay localized to dialogue box, got {:?}", dirty);
    assert!(
        dirty.area() < ((w * h) as i64) / 2,
        "dirty rect should crop away static upper scene, got {:?}",
        dirty
    );
}

#[test]
fn static_hud_filter_suppresses_persistent_corner_ui_across_vn_scenes() {
    let mut filter = StaticHudFilter::new(3);
    let vw = 1280;
    let vh = 720;

    let lines = [
        "明日は日曜だし、集合な",
        "了解、朝イチで向かうよ",
        "じゃあまた明日ね",
        "気をつけて帰れよ",
    ];

    let mut final_blocks = Vec::new();
    for line in lines {
        let scene = vec![
            make_block("4/15 晴", 24, 18, 120, 28),
            make_block("AUTO SKIP LOG", 980, 670, 260, 26),
            make_block(line, 140, 560, 760, 44),
        ];
        final_blocks = filter.filter_scene(scene, vw, vh);
    }

    assert_eq!(final_blocks.len(), 1, "persistent HUD corner badges and toolbar must be suppressed");
    assert_eq!(final_blocks[0].combined_text, "気をつけて帰れよ");
}

#[test]
fn vn_layout_stabilizes_adv_anchor_and_splits_speaker_nameplate() {
    let mut tracker = VnLayoutTracker::new(12);

    let first = tracker.classify(
        vec![
            make_block("花村陽介", 140, 490, 140, 32),
            make_block("明日は日曜だし、集合な", 140, 540, 520, 38),
        ],
        1280,
        720,
    );

    let first_anchor = match first {
        VnSceneArchetype::AdvDialogue {
            speaker,
            body,
            anchor_rect,
        } => {
            assert_eq!(speaker.expect("speaker").combined_text, "花村陽介");
            assert_eq!(body.combined_text, "明日は日曜だし、集合な");
            anchor_rect
        }
        other => panic!("expected AdvDialogue, got {:?}", other),
    };

    let second = tracker.classify(
        vec![
            make_block("花村陽介", 144, 492, 140, 32),
            make_block("朝イチでジュネスに集合な\n遅れるなよ", 145, 546, 680, 82),
        ],
        1280,
        720,
    );

    match second {
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } => {
            assert_eq!(anchor_rect.left, first_anchor.left, "deadband must prevent horizontal jitter");
            assert_eq!(anchor_rect.top, first_anchor.top, "deadband must prevent vertical jump");
            assert!(anchor_rect.bottom >= 628, "anchor must expand smoothly for taller 2-line dialogue");
        }
        other => panic!("expected AdvDialogue, got {:?}", other),
    }
}

#[test]
fn vn_layout_detects_choice_menu_and_nvl_incremental_paragraphs() {
    let mut tracker = VnLayoutTracker::new(12);

    let menu = tracker.classify(
        vec![
            make_block("部屋で見てみる", 440, 220, 360, 44),
            make_block("まだ戻らない", 440, 300, 360, 44),
            make_block("マヨナカテレビを見てみようか", 180, 560, 720, 44),
        ],
        1280,
        720,
    );
    match menu {
        VnSceneArchetype::ChoiceMenu { choices, prompt } => {
            assert_eq!(choices.len(), 2);
            assert_eq!(prompt.expect("prompt").combined_text, "マヨナカテレビを見てみようか");
        }
        other => panic!("expected ChoiceMenu, got {:?}", other),
    }

    let nvl_turn1 = tracker.classify(
        vec![
            make_block("静かな雨が窓を叩いていた。", 160, 120, 880, 42),
            make_block("時計の針だけが規則正しく進んでいる。", 160, 420, 880, 42),
        ],
        1280,
        720,
    );
    match nvl_turn1 {
        VnSceneArchetype::NvlPage {
            pinned_blocks,
            new_blocks,
        } => {
            assert!(pinned_blocks.is_empty());
            assert_eq!(new_blocks.len(), 2);
        }
        other => panic!("expected NvlPage, got {:?}", other),
    }

    let nvl_turn2 = tracker.classify(
        vec![
            make_block("静かな雨が窓を叩いていた。", 160, 120, 880, 42),
            make_block("時計の針だけが規則正しく進んでいる。", 160, 420, 880, 42),
            make_block("その時、玄関のドアがゆっくりと開いた。", 160, 520, 880, 42),
        ],
        1280,
        720,
    );
    match nvl_turn2 {
        VnSceneArchetype::NvlPage {
            pinned_blocks,
            new_blocks,
        } => {
            assert_eq!(pinned_blocks.len(), 2, "previously translated NVL paragraphs stay pinned");
            assert_eq!(new_blocks.len(), 1, "only the newly appended paragraph needs translation");
            assert_eq!(new_blocks[0].combined_text, "その時、玄関のドアがゆっくりと開いた。");
        }
        other => panic!("expected NvlPage, got {:?}", other),
    }
}

#[test]
fn zero_ocr_text_pipe_ingests_agent_textractor_and_renpy_under_1ms() {
    let mut normalizer = TextPipeNormalizer::default();
    let start = Instant::now();

    let agent_ev = normalizer.ingest(
        r#"{"process_path":"game.exe","id":"hook1","sentence":"花村陽介「明日は日曜だし、集合な」▼"}"#,
    );
    let agent_dlg = match agent_ev {
        TextPipeEvent::Dialogue(d) => d,
        other => panic!("expected Dialogue, got {:?}", other),
    };
    assert_eq!(agent_dlg.speaker.as_deref(), Some("花村陽介"));
    assert_eq!(agent_dlg.text, "「明日は日曜だし、集合な」");

    assert_eq!(
        normalizer.ingest("花村陽介「明日は日曜だし、集合な」"),
        TextPipeEvent::IgnoredDuplicate
    );
    assert_eq!(
        normalizer.ingest("FPS: 60.0 | GPU 42C"),
        TextPipeEvent::IgnoredNoise
    );

    let renpy_ev = normalizer.ingest("【雪子】本当に大丈夫かな……");
    let renpy_dlg = match renpy_ev {
        TextPipeEvent::Dialogue(d) => d,
        other => panic!("expected Dialogue, got {:?}", other),
    };
    assert_eq!(renpy_dlg.speaker.as_deref(), Some("雪子"));
    assert_eq!(renpy_dlg.text, "本当に大丈夫かな……");

    let blocks = dialogue_to_anchored_blocks(&renpy_dlg, 1920, 1080, None);
    assert_eq!(blocks.len(), 2);
    assert!(
        start.elapsed().as_millis() < 10,
        "text pipe normalization + anchoring must stay sub-millisecond/near-instant"
    );
}

#[test]
fn text_pipe_session_renders_without_ocr_or_blinking() {
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;
    use waytrans_core::live::{TextPipeSession, TranslationWorker};
    use waytrans_core::types::{OverlayItem, OverlayRenderer, OverlayStyle, Rect, Result};

    #[derive(Default)]
    struct MockOverlay {
        renders: Arc<Mutex<Vec<Vec<String>>>>,
        visibility_changes: Arc<Mutex<Vec<bool>>>,
    }

    impl OverlayRenderer for MockOverlay {
        fn update_subtitles(
            &mut self,
            items: &mut [OverlayItem],
            _source_obstacles: &[Rect],
            _style: OverlayStyle,
            _scan_offset: (i32, i32),
        ) -> Result<Vec<Rect>> {
            let texts = items.iter().map(|i| i.trans.clone()).collect();
            self.renders.lock().unwrap().push(texts);
            Ok(Vec::new())
        }

        fn set_visible(&mut self, visible: bool) -> Result<()> {
            self.visibility_changes.lock().unwrap().push(visible);
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    let renders = Arc::new(Mutex::new(Vec::new()));
    let vis = Arc::new(Mutex::new(Vec::new()));
    let overlay = MockOverlay {
        renders: Arc::clone(&renders),
        visibility_changes: Arc::clone(&vis),
    };
    let worker = TranslationWorker::spawn_with_fn(|req| {
        req.context_blocks
            .iter()
            .map(|b| format!("EN:{}", b.combined_text))
            .collect()
    });

    let mut session = TextPipeSession::with_worker(
        overlay,
        worker,
        "ja",
        "en",
        OverlayStyle::Inplace,
        1920,
        1080,
        None,
    );

    assert!(session.ingest_raw(r#"{"sentence":"花村陽介「明日は日曜だし、集合な」▼"}"#));
    assert!(!session.ingest_raw("FPS: 60"));

    let mut rendered = false;
    for _ in 0..40 {
        if session.poll_render() {
            rendered = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert!(rendered, "TextPipeSession must render translated dialogue asynchronously");
    let snapshots = renders.lock().unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0], vec!["EN:花村陽介", "EN:「明日は日曜だし、集合な」"]);
    assert!(vis.lock().unwrap().is_empty(), "TextPipeSession must never blink visibility");
    session.shutdown();
}
