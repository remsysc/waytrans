use std::time::Instant;

use waytrans_core::diff::compute_image_signature;
use waytrans_core::settle::{PixelSettleGate, SettleDecision, StaticHudFilter};
use waytrans_core::text_pipe::{
    dialogue_to_anchored_blocks, parse_pipe_payload, split_speaker_and_dialogue, TextPipeEvent,
    TextPipeNormalizer,
};
use waytrans_core::types::{DialogueBlock, Frame, OcrLine, Rect};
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
fn settle_gate_forces_ocr_when_animation_never_settles() {
    let mut gate = PixelSettleGate::new(2, 12, 4, 24).with_max_mutating_frames(8);
    let w = 1280;
    let h = 720;

    let mut first = true;
    let mut run_ocr_count = 0usize;
    for i in 0..40u32 {
        let frame = render_vn_frame(w, h, (i % 5 + 1) as usize);
        let sig = compute_image_signature(&frame, &[]);
        let decision = gate.observe(sig, w, h);
        if matches!(decision, SettleDecision::RunOcr { .. }) {
            if !first {
                run_ocr_count += 1;
            }
            first = false;
        }
    }
    assert!(
        run_ocr_count >= 1,
        "continuous animation must still trigger OCR via the max_mutating_frames cap"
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
        final_blocks = filter.filter_scene(scene, vw, vh, (0, 0));
    }

    assert_eq!(final_blocks.len(), 1, "persistent HUD corner badges and toolbar must be suppressed");
    assert_eq!(final_blocks[0].combined_text, "気をつけて帰れよ");
}

#[test]
fn static_hud_filter_never_suppresses_speaker_nameplate() {
    let mut filter = StaticHudFilter::new(3);
    let vw = 1920;
    let vh = 1080;

    for _ in 0..6 {
        let scene = vec![
            make_block("牧瀬紅莉栖", 140, 690, 220, 40),
            make_block("明日は日曜だし、集合な", 140, 750, 900, 60),
        ];
        let out = filter.filter_scene(scene, vw, vh, (0, 0));
        assert!(
            out.iter().any(|b| b.combined_text == "牧瀬紅莉栖"),
            "speaker nameplate above a dialogue body must never be suppressed"
        );
    }
}

#[test]
fn static_hud_filter_uses_full_monitor_geometry_for_cropped_scan() {
    let mut filter = StaticHudFilter::new(3);
    let vw = 1920;
    let vh = 1080;

    let scene = vec![make_block("はい", 140, 40, 220, 40)];
    let out = filter.filter_scene(scene, vw, vh, (0, 702));
    assert_eq!(out.len(), 1, "middle-of-screen dialogue in a bottom-zone crop must be preserved");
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
            extra_blocks,
        } => {
            assert_eq!(speaker.expect("speaker").combined_text, "花村陽介");
            assert_eq!(body.combined_text, "明日は日曜だし、集合な");
            assert!(extra_blocks.is_empty());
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
fn vn_layout_anchor_shrinks_back_for_short_reply() {
    let mut tracker = VnLayoutTracker::new(12);

    match tracker.classify(
        vec![
            make_block("牧瀬紅莉栖", 140, 690, 220, 40),
            make_block("ええ、理論上は間違いないわ。\nでも過去の観測結果を変えれば、\n現在の世界線にも影響が出るはずよ。", 140, 750, 1400, 150),
        ],
        1920,
        1080,
    ) {
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } => {
            assert!(anchor_rect.bottom >= 900, "3-line dialogue body should be tall");
        }
        other => panic!("expected AdvDialogue, got {:?}", other),
    }

    match tracker.classify(
        vec![
            make_block("牧瀬紅莉栖", 140, 690, 220, 40),
            make_block("「はい」", 140, 750, 500, 40),
        ],
        1920,
        1080,
    ) {
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } => {
            assert!(
                anchor_rect.bottom <= 800,
                "anchor must shrink back to the short reply bounds, got {:?}",
                anchor_rect
            );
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
        VnSceneArchetype::ChoiceMenu {
            choices,
            prompt,
            extra_blocks,
        } => {
            assert_eq!(choices.len(), 2);
            assert_eq!(prompt.expect("prompt").combined_text, "マヨナカテレビを見てみようか");
            assert!(extra_blocks.is_empty());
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
fn vn_layout_slanted_stacked_choices_form_a_menu_not_a_giant_box() {
    let mut tracker = VnLayoutTracker::new(12);

    let scene = tracker.classify(
        vec![
            make_block("部屋で見てみる", 262, 108, 400, 30),
            make_block("まだ戻らない", 180, 190, 340, 30),
            make_block("マヨナカテレビを見てみようか", 200, 360, 720, 34),
        ],
        1920,
        1080,
    );

    match scene {
        VnSceneArchetype::ChoiceMenu { choices, .. } => {
            assert_eq!(choices.len(), 3, "slanted/stepped Persona 4 choices must not be merged");
        }
        other => panic!("expected ChoiceMenu, got {:?}", other),
    }
}

#[test]
fn vn_layout_horizontal_choices_are_detected() {
    let mut tracker = VnLayoutTracker::new(12);

    let scene = tracker.classify(
        vec![
            make_block("はい", 300, 500, 220, 60),
            make_block("いいえ", 800, 505, 220, 60),
        ],
        1280,
        720,
    );

    match scene {
        VnSceneArchetype::ChoiceMenu { choices, .. } => {
            assert_eq!(choices.len(), 2);
        }
        other => panic!("expected ChoiceMenu for horizontal choices, got {:?}", other),
    }
}

#[test]
fn vn_layout_rejects_speaker_body_regardless_of_viewport_band() {
    let mut tracker = VnLayoutTracker::new(12);

    let scene = tracker.classify(
        vec![
            make_block("花村陽介", 140, 60, 140, 32),
            make_block("明日は日曜だし、集合な", 140, 110, 520, 38),
        ],
        1280,
        720,
    );

    match scene {
        VnSceneArchetype::AdvDialogue { .. } => {}
        other => panic!("speaker+body header must not be misread as a choice menu, got {:?}", other),
    }
}

#[test]
fn vn_layout_nvl_requires_substantial_paragraphs() {
    let mut tracker = VnLayoutTracker::new(12);

    let corner_hud = tracker.classify(
        vec![
            make_block("4/15 晴", 24, 18, 120, 28),
            make_block("明日は日曜だし、集合な", 140, 780, 900, 60),
        ],
        1920,
        1080,
    );
    match corner_hud {
        VnSceneArchetype::NvlPage { .. } => {
            panic!("tiny corner HUD badge + bottom ADV box must not trigger NVL")
        }
        _ => {}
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
fn text_pipe_repeated_short_lines_are_not_dropped() {
    let mut normalizer = TextPipeNormalizer::new(true);

    assert!(matches!(
        normalizer.ingest("「はい」"),
        TextPipeEvent::Dialogue(_)
    ));
    assert!(matches!(
        normalizer.ingest("「……っ」"),
        TextPipeEvent::Dialogue(_)
    ));
    assert!(matches!(
        normalizer.ingest("……"),
        TextPipeEvent::Dialogue(_)
    ));
    assert!(
        matches!(
            normalizer.ingest("「はい」"),
            TextPipeEvent::Dialogue(_)
        ),
        "a repeated line separated by another line must never be deduped away"
    );
    assert!(matches!(
        normalizer.ingest("「はい」"),
        TextPipeEvent::IgnoredDuplicate
    ));
}

#[test]
fn vn_layout_resets_adv_anchor_between_scenes_and_follows_large_jump() {
    let mut tracker = VnLayoutTracker::new(12);

    let scene_a = tracker.classify(
        vec![make_block("最初の台詞です", 140, 500, 500, 40)],
        1280,
        720,
    );
    assert!(matches!(
        scene_a,
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } if anchor_rect.top == 500
    ));

    assert_eq!(tracker.classify(vec![], 1280, 720), VnSceneArchetype::Empty);

    let scene_b = tracker.classify(
        vec![make_block("次のシーンの台詞", 140, 120, 500, 40)],
        1280,
        720,
    );
    match scene_b {
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } => {
            assert_eq!(anchor_rect.top, 120, "anchor must reset after Empty scene");
        }
        other => panic!("expected AdvDialogue, got {:?}", other),
    }

    let scene_jump = tracker.classify(
        vec![make_block("大きく移動した台詞", 140, 480, 500, 40)],
        1280,
        720,
    );
    match scene_jump {
        VnSceneArchetype::AdvDialogue { anchor_rect, .. } => {
            assert_eq!(anchor_rect.top, 480, "anchor must follow jumps beyond deadband");
        }
        other => panic!("expected AdvDialogue, got {:?}", other),
    }
}

#[test]
fn vn_layout_separates_merged_horizontal_choices() {
    let mut tracker = VnLayoutTracker::new(12);
    let merged = make_block("はい\u{3000}いいえ", 300, 500, 620, 44);
    match tracker.classify(vec![merged], 1280, 720) {
        VnSceneArchetype::ChoiceMenu { choices, .. } => {
            assert_eq!(choices.len(), 2);
            assert_eq!(choices[0].combined_text, "はい");
            assert_eq!(choices[1].combined_text, "いいえ");
        }
        other => panic!("expected ChoiceMenu, got {:?}", other),
    }
}

#[test]
fn static_hud_filter_preserves_short_dialogue_lines() {
    let mut filter = StaticHudFilter::new(3);
    for _ in 0..5 {
        let scene = vec![
            make_block("え？", 140, 920, 90, 38),
            make_block("明日は日曜だし、集合な", 140, 860, 760, 44),
        ];
        let out = filter.filter_scene(scene, 1920, 1080, (0, 0));
        assert!(
            out.iter().any(|b| b.combined_text == "え？"),
            "short dialogue interjection in dialogue box must survive StaticHudFilter"
        );
    }
}

#[test]
fn text_pipe_does_not_split_narration_quotes_or_timestamps() {
    assert_eq!(
        split_speaker_and_dialogue("彼女は小さく「わかった」と言った。"),
        (None, "彼女は小さく「わかった」と言った。".to_string())
    );
    assert_eq!(
        split_speaker_and_dialogue("花村陽介「明日は日曜だし、集合な」"),
        (Some("花村陽介".to_string()), "「明日は日曜だし、集合な」".to_string())
    );
    assert_eq!(
        split_speaker_and_dialogue("時刻は12:30になった。"),
        (None, "時刻は12:30になった。".to_string())
    );
    assert_eq!(
        split_speaker_and_dialogue("http://example.comを見た"),
        (None, "http://example.comを見た".to_string())
    );
}

#[test]
fn text_pipe_parse_payload_accepts_integer_id_and_extra_keys() {
    let (speaker, text, id) = parse_pipe_payload(r#"{"id":42,"name":"花村陽介","message":"こんにちは"}"#);
    assert_eq!(speaker.as_deref(), Some("花村陽介"));
    assert_eq!(text, "こんにちは");
    assert_eq!(id.as_deref(), Some("42"));

    let (speaker, text, id) = parse_pipe_payload(r#"{"character":"雪子","original":"よろしく"}"#);
    assert_eq!(speaker.as_deref(), Some("雪子"));
    assert_eq!(text, "よろしく");
    assert_eq!(id, None);
}

#[test]
fn text_pipe_narrow_calibrated_box_does_not_panic() {
    let incoming = waytrans_core::text_pipe::IncomingDialogue {
        speaker: Some("花村陽介".to_string()),
        text: "明日は日曜だし、集合な".to_string(),
        raw: String::new(),
        source_id: None,
    };
    let narrow = Rect::from_xywh(0, 0, 100, 40);
    let blocks = dialogue_to_anchored_blocks(&incoming, 1920, 1080, Some(narrow));
    assert_eq!(blocks.len(), 2);
    assert!(
        blocks[1].height() <= narrow.height(),
        "body block must respect the calibrated box height, got {}",
        blocks[1].height()
    );
}

#[test]
fn text_pipe_session_renders_without_ocr_or_blinking() {
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;
    use waytrans_core::live::{TextPipeSession, TranslationWorker};
    use waytrans_core::types::{OverlayItem, OverlayRenderer, Result};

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
        None,
        "ja",
        "en",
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

#[test]
fn text_pipe_session_solid_bar_speaker_above_body_and_dismiss() {
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;
    use waytrans_core::live::{TextPipeSession, TranslationWorker};
    use waytrans_core::types::{MaskMode, OverlayItem, OverlayRenderer, Result};

    #[derive(Default)]
    struct CaptureOverlay {
        batches: Arc<Mutex<Vec<Vec<(String, i32, MaskMode)>>>>,
    }

    impl OverlayRenderer for CaptureOverlay {
        fn update_subtitles(
            &mut self,
            items: &mut [OverlayItem],
            _source_obstacles: &[Rect],
            _scan_offset: (i32, i32),
        ) -> Result<Vec<Rect>> {
            let batch = items
                .iter()
                .map(|i| (i.trans.clone(), i.pos_y, i.mask_mode))
                .collect();
            self.batches.lock().unwrap().push(batch);
            Ok(Vec::new())
        }

        fn set_visible(&mut self, _visible: bool) -> Result<()> {
            Ok(())
        }

        fn shutdown(&mut self) {}
    }

    let batches = Arc::new(Mutex::new(Vec::new()));
    let overlay = CaptureOverlay {
        batches: Arc::clone(&batches),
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
        None,
        "ja",
        "en",
        1920,
        1080,
        None,
    );

    assert!(session.ingest_raw("【雪子】こんにちは"));
    assert!(!session.ingest_raw("【雪子】こんにちは"));
    for _ in 0..40 {
        if session.poll_render() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    assert!(session.ingest_raw("【陽介】おはよう"));
    for _ in 0..40 {
        if session.poll_render() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    session.dismiss();

    let recorded = batches.lock().unwrap();
    assert_eq!(recorded.len(), 3, "two lines + dismiss");
    assert_eq!(recorded[0].len(), 2);
    assert!(recorded[0][0].1 < recorded[0][1].1, "speaker must render above body");
    assert_eq!(recorded[0][0].2, MaskMode::OpaqueFill);
    assert_eq!(recorded[0][1].2, MaskMode::OpaqueFill);
    assert!(recorded[2].is_empty(), "dismiss must clear the bar");
    session.shutdown();
}

#[test]
fn mask_mode_matches_zone_archetype() {
    use waytrans_core::types::MaskMode;
    assert_eq!(MaskMode::from_role("choice"), MaskMode::OpaqueFill);
    assert_eq!(MaskMode::from_role("dialogue"), MaskMode::InkPatch);
    assert_eq!(MaskMode::from_role("prompt"), MaskMode::InkPatch);
    assert_eq!(MaskMode::from_role("speaker"), MaskMode::InkPatch);
    assert_eq!(MaskMode::from_role("hud"), MaskMode::Ignore);
}

#[test]
fn vn_layout_choice_menu_preserves_extra_lower_blocks() {
    let mut tracker = VnLayoutTracker::new(12);
    let menu = tracker.classify(
        vec![
            make_block("落ち着け", 80, 120, 260, 44),
            make_block("雪子に連絡を", 80, 190, 320, 44),
            make_block("千枝に連絡を", 80, 260, 320, 44),
            make_block("花村 陽介", 80, 500, 480, 40),
            make_block("どうなってんだ一体…？", 120, 560, 620, 48),
        ],
        1280,
        720,
    );
    match menu {
        VnSceneArchetype::ChoiceMenu {
            choices,
            prompt,
            extra_blocks,
        } => {
            assert_eq!(choices.len(), 3);
            assert!(prompt.is_some());
            assert_eq!(
                extra_blocks.len(),
                1,
                "ChoiceMenu must preserve all lower blocks instead of dropping extra lower lines"
            );
        }
        other => panic!("expected ChoiceMenu, got {:?}", other),
    }
}
