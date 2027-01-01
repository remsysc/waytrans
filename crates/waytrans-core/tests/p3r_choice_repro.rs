use waytrans_core::types::{DialogueBlock, MaskMode, OcrLine};
use waytrans_core::vn_layout::{
    BlockRole, LayoutSlot, NormRect, SlotStatus, VnLayoutProfile, VnLayoutTracker,
};

fn block(text: &str, left: i32, top: i32, w: i32, h: i32) -> DialogueBlock {
    let line = OcrLine {
        text: text.to_string(),
        left,
        top,
        width: w,
        height: h,
        conf: 95.0,
    };
    DialogueBlock {
        lines: vec![line],
        left,
        top,
        right: left + w,
        bottom: top + h,
        combined_text: text.to_string(),
        avg_line_height: h.max(1),
    }
}

fn persona3_tracker() -> VnLayoutTracker {
    let profile = VnLayoutProfile {
        schema_version: 1,
        profile_key: "persona3-test".into(),
        dialogue_slot: Some(LayoutSlot {
            rect: NormRect {
                x: 0.3296875,
                y: 0.7916667,
                w: 0.32031247,
                h: 0.08101851,
            },
            baseline_line_h_norm: 0.035185184,
            dark_background: None,
            observations: 28,
            consecutive_misses: 0,
            status: SlotStatus::Proved,
        }),
        speaker_slot: Some(LayoutSlot {
            rect: NormRect {
                x: 0.2825521,
                y: 0.73935187,
                w: 0.058072895,
                h: 0.03472221,
            },
            baseline_line_h_norm: 0.027314816,
            dark_background: None,
            observations: 9,
            consecutive_misses: 0,
            status: SlotStatus::Proved,
        }),
        choice_region: Some(LayoutSlot {
            rect: NormRect {
                x: 0.22239584,
                y: 0.3962963,
                w: 0.55,
                h: 0.37962964,
            },
            baseline_line_h_norm: 0.02888889,
            dark_background: None,
            observations: 42,
            consecutive_misses: 0,
            status: SlotStatus::Proved,
        }),
    };
    VnLayoutTracker::from_profile(profile, 12)
}

#[test]
fn p3r_choice_menu_stays_choice_role_with_speaker_and_dimmed_dialogue_variants() {
    let choice0 = block("一緒に行こう", 1194, 675, 212, 33);
    let choice1 = block("考えさせて", 1222, 738, 150, 33);
    let speaker = block("伊織 順平", 545, 798, 107, 26);
    let dimmed1 = block("それで早く出発しようって話だけど", 635, 855, 475, 34);
    let dimmed2 = block("もう時間的にもぎりぎりだしね", 635, 898, 430, 34);

    let variants: Vec<(&str, Vec<DialogueBlock>)> = vec![
        ("choices only", vec![choice0.clone(), choice1.clone()]),
        (
            "choices + speaker + 2 dimmed dialogue lines",
            vec![
                choice0.clone(),
                choice1.clone(),
                speaker.clone(),
                dimmed1.clone(),
                dimmed2.clone(),
            ],
        ),
        (
            "choices + 2 dimmed dialogue lines without speaker",
            vec![
                choice0.clone(),
                choice1.clone(),
                dimmed1.clone(),
                dimmed2.clone(),
            ],
        ),
        (
            "choices + speaker without dimmed dialogue",
            vec![choice0.clone(), choice1.clone(), speaker.clone()],
        ),
        (
            "choices + speaker + dimmed + extra hud blocks",
            vec![
                choice0.clone(),
                choice1.clone(),
                speaker.clone(),
                dimmed1.clone(),
                dimmed2.clone(),
                block("マップ", 110, 1015, 90, 30),
                block("ログ", 290, 1015, 80, 30),
                block("メニュー", 450, 1015, 120, 30),
            ],
        ),
    ];

    for (label, blocks) in variants {
        let mut fresh = persona3_tracker();
        let arch = fresh.classify(blocks, 1920, 1080);
        let classified = arch.clone().into_classified_blocks();
        let choices: Vec<_> = classified
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .collect();
        assert_eq!(
            choices.len(),
            2,
            "{label}: expected 2 Choice items, got {:?} from {:?}",
            classified,
            arch
        );
        assert_eq!(choices[0].block.combined_text, "一緒に行こう", "{label}");
        assert_eq!(choices[1].block.combined_text, "考えさせて", "{label}");
        for cb in &choices {
            assert_eq!(
                MaskMode::from_role(cb.role.as_str()),
                MaskMode::OpaqueFill,
                "{label}: choices must use OpaqueFill"
            );
        }
        let dialogue_choices = classified
            .iter()
            .filter(|cb| {
                cb.role == BlockRole::Dialogue
                    && (cb.block.combined_text == "一緒に行こう"
                        || cb.block.combined_text == "考えさせて")
            })
            .count();
        assert_eq!(
            dialogue_choices, 0,
            "{label}: choice strings must never be classified as Dialogue"
        );
    }
}

#[test]
fn p3r_same_tracker_scan_to_scan_role_does_not_flip() {
    let tracker = &mut persona3_tracker();
    let c0 = block("一緒に行こう", 1194, 675, 212, 33);
    let c1 = block("考えさせて", 1222, 738, 150, 33);
    let sp = block("伊織 順平", 545, 798, 107, 26);
    let d1 = block("それで早く出発しようって話だけど", 635, 855, 475, 34);

    let sequence = [
        vec![c0.clone(), c1.clone(), sp.clone(), d1.clone()],
        vec![c0.clone(), c1.clone()],
        vec![c0.clone(), c1.clone(), d1.clone()],
        vec![c0.clone(), c1.clone(), sp.clone()],
        vec![c0.clone(), c1.clone(), sp.clone(), d1.clone()],
    ];
    for (idx, blocks) in sequence.into_iter().enumerate() {
        let classified = tracker
            .classify_with_occlusion(blocks, 1920, 1080, false)
            .into_classified_blocks();
        let choice_texts: Vec<&str> = classified
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .map(|cb| cb.block.combined_text.as_str())
            .collect();
        assert_eq!(
            choice_texts,
            vec!["一緒に行こう", "考えさせて"],
            "scan {idx}: choice roles must not flip between scans: {:?}",
            classified
        );
    }
}

#[test]
fn p3r_choice_menu_ignores_interleaved_off_menu_block() {
    let mut tracker = persona3_tracker();
    let c0 = block("一緒に行こう", 1253, 665, 150, 52);
    let far_left_hud = block("いい", 140, 713, 44, 39);
    let c1 = block("考えさせて", 1209, 724, 182, 57);
    let classified = tracker
        .classify_with_occlusion(vec![c0, far_left_hud, c1], 1920, 1080, false)
        .into_classified_blocks();
    let choices: Vec<&str> = classified
        .iter()
        .filter(|cb| cb.role == BlockRole::Choice)
        .map(|cb| cb.block.combined_text.as_str())
        .collect();
    assert_eq!(
        choices,
        vec!["一緒に行こう", "考えさせて"],
        "an off-menu block whose top interleaves the choice rows must not split the choice column"
    );
}

#[test]
fn p3r_choice_holdover_survives_dropout_and_resets_when_menu_closes() {
    let c0 = block("一緒に行こう", 1196, 664, 215, 52);
    let c1 = block("考えさせて", 1209, 724, 182, 57);
    let c1_misread = block("考そさせて", 1209, 724, 182, 57);
    let dialogue = block("つか、もう出発する感じ?", 748, 846, 349, 56);

    let mut tracker = persona3_tracker();
    let initial = tracker
        .classify_with_occlusion(vec![c0.clone(), c1.clone()], 1920, 1080, false)
        .into_classified_blocks();
    assert_eq!(
        initial
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .count(),
        2
    );

    for scan in 0..3 {
        let classified = tracker
            .classify_with_occlusion(
                vec![c1_misread.clone(), dialogue.clone()],
                1920,
                1080,
                false,
            )
            .into_classified_blocks();
        let choices: Vec<&str> = classified
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .map(|cb| cb.block.combined_text.as_str())
            .collect();
        assert_eq!(
            choices,
            vec!["考そさせて"],
            "scan {scan}: a transient single-choice OCR dropout must keep the remaining choice role"
        );
    }

    let _ = tracker.classify(Vec::new(), 1920, 1080);
    let after_empty = tracker
        .classify_with_occlusion(
            vec![c1_misread.clone(), dialogue.clone()],
            1920,
            1080,
            false,
        )
        .into_classified_blocks();
    assert_eq!(
        after_empty
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .count(),
        0,
        "an intervening empty menu-closed scan must clear choice holdover"
    );

    let mut budget_tracker = persona3_tracker();
    let _ = budget_tracker.classify_with_occlusion(vec![c0, c1], 1920, 1080, false);
    for scan in 0..5 {
        let held = budget_tracker
            .classify_with_occlusion(
                vec![c1_misread.clone(), dialogue.clone()],
                1920,
                1080,
                false,
            )
            .into_classified_blocks();
        assert_eq!(
            held.iter()
                .filter(|cb| cb.role == BlockRole::Choice)
                .count(),
            1,
            "hold scan {scan} should still hold the choice role"
        );
    }
    let expired = budget_tracker
        .classify_with_occlusion(vec![c1_misread, dialogue], 1920, 1080, false)
        .into_classified_blocks();
    assert_eq!(
        expired
            .iter()
            .filter(|cb| cb.role == BlockRole::Choice)
            .count(),
        0,
        "holdover must expire after the miss budget so a closed menu does not pin stale choices"
    );
}
