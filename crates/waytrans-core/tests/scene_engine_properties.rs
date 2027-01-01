use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use waytrans_core::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
use waytrans_core::identity::{classify_observation, ObservationRelation};
use waytrans_core::scene::{
    ContentRev, Epoch, Fence, GroupId, ObservedBlock, PresentationStyle, SceneSlot, SlotContent,
    SlotId,
};
use waytrans_core::types::{
    boxes_overlap, DialogueBlock, MaskMode, OcclusionMode, OcrLine, Rect, RenderPlan,
};
use waytrans_core::vn_layout::BlockRole;

const SEQUENCE_COUNT: usize = 512;
const STEPS_MIN: usize = 18;
const STEPS_MAX: usize = 34;
const DIALOGUE_A: &str = "if I do, will you come with me?";
const DIALOGUE_B: &str = "What time to depart?";
const DIALOGUE_C: &str = "The rain keeps falling on the quiet street.";
const CHOICE_A: &str = "Yes, let's go";
const CHOICE_B: &str = "No, not yet";
const FRAGMENT_A: &str = "if I do";
const FRAGMENT_B: &str = "ime to depart";
const DIGEST_A: &str = "A translated line";
const DIGEST_B: &str = "B translated line";
const DIGEST_C: &str = "C translated line";
const DIALOGUE_A_RECT: (i32, i32, i32, i32) = (100, 400, 480, 72);
const DIALOGUE_B_RECT: (i32, i32, i32, i32) = (100, 280, 420, 64);
const CHOICE_A_RECT: (i32, i32, i32, i32) = (80, 140, 300, 48);
const CHOICE_B_RECT: (i32, i32, i32, i32) = (80, 204, 300, 48);
const PROMPT_RECT: (i32, i32, i32, i32) = (100, 500, 360, 44);
const SCAN_OFFSETS: [(i32, i32); 4] = [(10, 20), (40, 50), (0, 0), (-30, 25)];
const RESIZES: [(u32, u32, u32, u32); 3] = [
    (800, 600, 1920, 1080),
    (1024, 768, 1920, 1080),
    (1280, 720, 2560, 1440),
];

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, n: usize) -> usize {
        if n <= 1 {
            0
        } else {
            (self.next_u64() as usize) % n
        }
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        self.next_u64() % den < num
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct Coverage {
    malformed_ocr: u32,
    empty_ocr: u32,
    truncated_ocr: u32,
    jitter_ocr: u32,
    dimmed_if_i_do: u32,
    dimmed_ime_to_depart: u32,
    choice_open: u32,
    choice_toggle: u32,
    choice_close: u32,
    window_move: u32,
    window_resize: u32,
    stale_fence: u32,
    out_of_order_fence: u32,
    failed_translation: u32,
    failed_replacement: u32,
    retry_request: u32,
    pause: u32,
    resume: u32,
    occlusion: u32,
}

fn base_config() -> EngineConfig {
    EngineConfig {
        source_lang: "ja".to_string(),
        target_lang: "en".to_string(),
        occlusion_mode: OcclusionMode::Clip,
        absence_threshold: 2,
        choice_absence_threshold: 2,
        retry_backoff: Duration::from_millis(750),
        scan_offset: (10, 20),
        scan_w: 800,
        scan_h: 600,
        mon_w: 1920,
        mon_h: 1080,
    }
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect::from_xywh(x, y, w, h)
}

fn block(text: &str, size: (i32, i32, i32, i32)) -> DialogueBlock {
    let (x, y, w, h) = size;
    DialogueBlock {
        lines: vec![OcrLine {
            text: text.to_string(),
            left: x,
            top: y,
            width: w,
            height: h,
            conf: 95.0,
        }],
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
        combined_text: text.to_string(),
        avg_line_height: h,
    }
}

fn style_for(role: BlockRole, tag: u8) -> PresentationStyle {
    PresentationStyle {
        bg_patch: None,
        bg_rgba: Some([tag, tag, tag, 238]),
        bg_gradient: None,
        text_style: None,
        mask_mode: MaskMode::from_role(role.as_str()),
    }
}

fn observed(text: &str, size: (i32, i32, i32, i32), role: BlockRole, tag: u8) -> ObservedBlock {
    ObservedBlock {
        block: block(text, size),
        role,
        style: style_for(role, tag),
        speaker: None,
    }
}

fn ocr_event(engine: &SceneEngine, blocks: Vec<ObservedBlock>) -> EngineEvent {
    EngineEvent::OcrObserved {
        epoch: engine.epoch(),
        blocks,
        viewport_w: 900,
        viewport_h: 600,
    }
}

fn requests(effects: &[EngineEffect]) -> Vec<&waytrans_core::engine::SlotTranslationRequest> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::RequestTranslation(request) => Some(request),
            _ => None,
        })
        .collect()
}

fn fences(effects: &[EngineEffect]) -> Vec<Fence> {
    requests(effects).into_iter().map(|r| r.fence).collect()
}

fn cancels(effects: &[EngineEffect]) -> Vec<Fence> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::CancelTranslation(fence) => Some(*fence),
            _ => None,
        })
        .collect()
}

fn plans(effects: &[EngineEffect]) -> Vec<&RenderPlan> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::Present(plan) => Some(plan),
            _ => None,
        })
        .collect()
}

fn dispatch(engine: &mut SceneEngine, blocks: Vec<ObservedBlock>, now: Instant) -> Vec<EngineEffect> {
    let event = ocr_event(engine, blocks);
    engine.step(event, now)
}

fn complete(
    engine: &mut SceneEngine,
    fence: Fence,
    translation: &str,
    now: Instant,
) -> Vec<EngineEffect> {
    engine.step(
        EngineEvent::TranslationCompleted {
            fence,
            translation: translation.to_string(),
            speaker: None,
        },
        now,
    )
}

fn displayed_translation(slot: &SceneSlot) -> Option<&str> {
    slot.content.displayed().map(|d| d.translation.as_str())
}

fn slot_source_text(slot: &SceneSlot) -> Option<&str> {
    match &slot.content {
        SlotContent::Stable(displayed) => Some(displayed.source.raw_text.as_str()),
        SlotContent::Replacing { incoming, .. } => Some(incoming.source.raw_text.as_str()),
        SlotContent::Empty {
            pending: Some(pending),
        } => Some(pending.source.raw_text.as_str()),
        SlotContent::Failed { source, .. } => Some(source.raw_text.as_str()),
        SlotContent::Empty { pending: None } => None,
    }
}

fn initial_plan(config: &EngineConfig) -> RenderPlan {
    RenderPlan::visible(1, Vec::new(), Vec::new(), config.scan_offset, Vec::new())
}

#[test]
fn property_1_displayed_translation_never_disappears_before_commit_or_absence() {
    let now = Instant::now();
    let config = base_config();
    let mut engine = SceneEngine::new(config.clone());
    let a = observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10);
    let effects = dispatch(&mut engine, vec![a.clone()], now);
    let fence_a = fences(&effects)[0];
    complete(&mut engine, fence_a, DIGEST_A, now);
    assert_eq!(engine.slots().len(), 1);
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));

    let b = observed(DIALOGUE_B, DIALOGUE_A_RECT, BlockRole::Dialogue, 20);
    let effects = dispatch(&mut engine, vec![b.clone()], now);
    let fence_b = fences(&effects)[0];
    assert_ne!(fence_a, fence_b);
    assert!(plans(&effects).is_empty());
    assert!(matches!(engine.slots()[0].content, SlotContent::Replacing { .. }));
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));

    let restyled = observed(DIALOGUE_B, DIALOGUE_A_RECT, BlockRole::Dialogue, 90);
    let effects = dispatch(&mut engine, vec![restyled], now);
    assert!(fences(&effects).is_empty());
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));
    assert_eq!(
        engine.slots()[0].content.displayed().unwrap().style.bg_rgba,
        Some([90, 90, 90, 238])
    );

    let stale = complete(&mut engine, fence_a, "STALE", now);
    assert!(stale.is_empty());
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));

    let failed = engine.step(
        EngineEvent::TranslationFailed {
            fence: fence_b,
            reason: "network".to_string(),
        },
        now,
    );
    assert!(plans(&failed).is_empty());
    assert!(matches!(engine.slots()[0].content, SlotContent::Stable(_)));
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));

    let effects = dispatch(&mut engine, vec![b], now);
    let fence_b2 = fences(&effects)[0];
    let committed = complete(&mut engine, fence_b2, DIGEST_B, now);
    assert_eq!(plans(&committed).len(), 1);
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_B));
    let late = complete(&mut engine, fence_b, "LATE", now);
    assert!(late.is_empty());
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_B));

    let effects = dispatch(&mut engine, vec![a], now);
    let fence_a2 = fences(&effects)[0];
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_B));
    let effects = dispatch(&mut engine, vec![], now);
    assert!(plans(&effects).is_empty());
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_B));
    assert_eq!(engine.slots()[0].absent_streak, 1);
    assert!(cancels(&effects).is_empty());

    let effects = dispatch(&mut engine, vec![], now);
    assert!(engine.slots().is_empty());
    assert_eq!(cancels(&effects), vec![fence_a2]);
    let remapped = engine.step(
        EngineEvent::OcrObserved {
            epoch: Epoch(engine.epoch().0 + 1),
            blocks: vec![observed(DIALOGUE_B, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
            viewport_w: 900,
            viewport_h: 600,
        },
        now,
    );
    assert!(fences(&remapped).len() == 1);
    assert_eq!(engine.config().absence_threshold, config.absence_threshold);
}

#[test]
fn property_2_fragment_reads_never_evict_or_spawn_slots() {
    let now = Instant::now();
    let config = base_config();
    let mut engine = SceneEngine::new(config);
    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed(DIALOGUE_B, DIALOGUE_B_RECT, BlockRole::Dialogue, 11),
        ],
        now,
    );
    let found = fences(&effects);
    complete(&mut engine, found[0], DIGEST_A, now);
    complete(&mut engine, found[1], DIGEST_B, now);
    assert_eq!(engine.slots().len(), 2);
    let slot_a = engine
        .slots()
        .iter()
        .find(|s| slot_source_text(s) == Some(DIALOGUE_A))
        .unwrap()
        .id;
    let slot_b = engine
        .slots()
        .iter()
        .find(|s| slot_source_text(s) == Some(DIALOGUE_B))
        .unwrap()
        .id;

    let fragment_a = ObservedBlock {
        block: block(FRAGMENT_A, DIALOGUE_A_RECT),
        role: BlockRole::Dialogue,
        style: style_for(BlockRole::Dialogue, 25),
        speaker: None,
    };
    let mut fragment_b_block = block(FRAGMENT_B, DIALOGUE_B_RECT);
    fragment_b_block.right = fragment_b_block.left + 220;
    let fragment_b = ObservedBlock {
        block: fragment_b_block,
        role: BlockRole::Dialogue,
        style: style_for(BlockRole::Dialogue, 25),
        speaker: None,
    };
    assert_eq!(
        classify_observation(&fragment_a, engine.slots()),
        ObservationRelation::FragmentOf(slot_a)
    );
    assert_eq!(
        classify_observation(&fragment_b, engine.slots()),
        ObservationRelation::FragmentOf(slot_b)
    );

    let mut step_now = now;
    for _ in 0..6 {
        step_now += Duration::from_millis(5);
        let effects = dispatch(&mut engine, vec![], step_now);
        assert_eq!(engine.slots().len(), 2);
        assert_eq!(cancels(&effects).len(), 0);
        assert_eq!(engine.slots()[0].absent_streak, 1);
        let before_last_seen: Vec<_> = engine.slots().iter().map(|s| s.last_seen_at).collect();
        step_now += Duration::from_millis(5);
        let effects = dispatch(
            &mut engine,
            vec![
                ObservedBlock {
                    block: fragment_a.block.clone(),
                    role: fragment_a.role,
                    style: style_for(BlockRole::Dialogue, 20),
                    speaker: None,
                },
                ObservedBlock {
                    block: fragment_b.block.clone(),
                    role: fragment_b.role,
                    style: style_for(BlockRole::Dialogue, 20),
                    speaker: None,
                },
            ],
            step_now,
        );
        assert!(effects.is_empty());
        assert_eq!(engine.slots().len(), 2);
        assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_A));
        assert_eq!(displayed_translation(&engine.slots()[1]), Some(DIGEST_B));
        assert!(engine.slots().iter().all(|s| s.absent_streak == 0));
        assert!(engine
            .slots()
            .iter()
            .zip(before_last_seen.iter())
            .all(|(slot, previous)| slot.last_seen_at > *previous));
        assert_eq!(
            engine.slots()[0].content.displayed().unwrap().style.bg_rgba,
            Some([10, 10, 10, 238])
        );
        assert_eq!(
            engine.slots()[1].content.displayed().unwrap().style.bg_rgba,
            Some([11, 11, 11, 238])
        );
    }

    let mut truncated_b = block("ime to dep", DIALOGUE_B_RECT);
    truncated_b.right = truncated_b.left + 180;
    let truncated = ObservedBlock {
        block: truncated_b,
        role: BlockRole::Dialogue,
        style: style_for(BlockRole::Dialogue, 15),
        speaker: None,
    };
    assert_eq!(
        classify_observation(&truncated, engine.slots()),
        ObservationRelation::FragmentOf(slot_b)
    );
    let effects = dispatch(&mut engine, vec![truncated], step_now + Duration::from_millis(10));
    assert!(effects.is_empty());
    assert_eq!(engine.slots().len(), 2);

    dispatch(&mut engine, vec![], step_now + Duration::from_millis(20));
    dispatch(&mut engine, vec![], step_now + Duration::from_millis(30));
    assert!(engine.slots().is_empty());
}

#[test]
fn property_3_stale_out_of_order_and_failed_fences_are_isolated_per_slot() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(base_config());
    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed(DIALOGUE_B, DIALOGUE_B_RECT, BlockRole::Dialogue, 10),
        ],
        now,
    );
    let initial = fences(&effects);
    let fence_a0 = initial[0];
    let fence_b0 = initial[1];
    assert_ne!(fence_a0.slot_id, fence_b0.slot_id);
    complete(&mut engine, fence_b0, DIGEST_B, now);

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_C, DIALOGUE_A_RECT, BlockRole::Dialogue, 12)],
        now,
    );
    let fence_a1 = fences(&effects)[0];
    assert_eq!(cancels(&effects), vec![fence_a0]);
    assert_eq!(fences(&effects)[0].slot_id, fence_a0.slot_id);
    assert!(engine
        .slots()
        .iter()
        .any(|slot| slot.content.pending().map(|p| p.fence) == Some(fence_b0)
            || slot.id == fence_b0.slot_id));
    assert!(engine
        .slots()
        .iter()
        .any(|slot| slot.id == fence_b0.slot_id && displayed_translation(slot) == Some(DIGEST_B)));

    let stale = complete(&mut engine, fence_a0, "STALE", now);
    assert!(stale.is_empty());
    let cross = Fence {
        epoch: engine.epoch(),
        slot_id: fence_a1.slot_id,
        content_rev: ContentRev(fence_a1.content_rev.0 + 77),
    };
    assert!(complete(&mut engine, cross, "CROSS", now).is_empty());
    assert!(complete(&mut engine, fence_b0, "RESENT", now).is_empty());
    let committed = complete(&mut engine, fence_a1, DIGEST_C, now);
    assert_eq!(plans(&committed).len(), 1);
    assert_eq!(
        displayed_translation(engine.slots().iter().find(|s| s.id == fence_a1.slot_id).unwrap()),
        Some(DIGEST_C)
    );

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 20)],
        now,
    );
    let fence_a2 = fences(&effects)[0];
    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_B, DIALOGUE_A_RECT, BlockRole::Dialogue, 30)],
        now,
    );
    let fence_a3 = fences(&effects)[0];
    assert_eq!(cancels(&effects), vec![fence_a2]);
    assert!(complete(&mut engine, fence_a2, "OUT_OF_ORDER", now).is_empty());
    let committed = complete(&mut engine, fence_a3, "A3", now);
    assert_eq!(plans(&committed).len(), 1);
    assert_eq!(
        displayed_translation(engine.slots().iter().find(|s| s.id == fence_a3.slot_id).unwrap()),
        Some("A3")
    );

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_C, DIALOGUE_A_RECT, BlockRole::Dialogue, 30)],
        now,
    );
    let fence_a4 = fences(&effects)[0];
    let failed = engine.step(
        EngineEvent::TranslationFailed {
            fence: fence_a4,
            reason: "timeout".to_string(),
        },
        now,
    );
    assert!(plans(&failed).is_empty());
    assert!(complete(&mut engine, fence_a4, "LATE", now).is_empty());
    assert_eq!(
        displayed_translation(engine.slots().iter().find(|s| s.id == fence_a4.slot_id).unwrap()),
        Some("A3")
    );
    let retry = engine.step(EngineEvent::Tick, now + Duration::from_millis(900));
    assert!(fences(&retry).is_empty());

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_C, (100, 100, 380, 56), BlockRole::Dialogue, 10)],
        now,
    );
    let fence_new = fences(&effects)[0];
    let effects = engine.step(
        EngineEvent::TranslationFailed {
            fence: fence_new,
            reason: "timeout".to_string(),
        },
        now,
    );
    assert!(plans(&effects).is_empty());
    let early = engine.step(EngineEvent::Tick, now + Duration::from_millis(100));
    assert!(fences(&early).is_empty());
    let due = engine.step(EngineEvent::Tick, now + Duration::from_millis(800));
    let retried = fences(&due);
    assert_eq!(retried.len(), 1);
    assert_ne!(retried[0], fence_new);
    assert!(complete(&mut engine, fence_new, "STALE_RETRY", now).is_empty());
    let committed = complete(&mut engine, retried[0], "RETRIED", now);
    assert_eq!(plans(&committed).len(), 1);
    let slot = engine
        .slots()
        .iter()
        .find(|s| s.id == retried[0].slot_id)
        .unwrap();
    assert_eq!(displayed_translation(slot), Some("RETRIED"));
}

#[test]
fn property_4_choice_groups_update_and_evict_atomically() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(base_config());
    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
            observed(CHOICE_A, CHOICE_A_RECT, BlockRole::Choice, 235),
            observed(CHOICE_B, CHOICE_B_RECT, BlockRole::Choice, 34),
        ],
        now,
    );
    let pending = fences(&effects);
    assert_eq!(pending.len(), 4);
    let group_a = requests(&effects)
        .iter()
        .find(|r| r.role == BlockRole::Choice && r.block.combined_text == CHOICE_A)
        .and_then(|r| r.group_id);
    assert!(group_a.is_some());
    for req in requests(&effects) {
        if req.role == BlockRole::Choice {
            assert_eq!(req.group_id, group_a);
        } else {
            assert_eq!(req.group_id, None);
        }
    }
    for (index, fence) in pending.iter().enumerate() {
        complete(&mut engine, *fence, &format!("T{index}"), now);
    }
    let choice_ids: Vec<SlotId> = engine
        .slots()
        .iter()
        .filter(|s| s.role == BlockRole::Choice)
        .map(|s| s.id)
        .collect();
    assert_eq!(choice_ids.len(), 2);
    assert!(engine
        .slots()
        .iter()
        .filter(|s| s.role == BlockRole::Choice)
        .all(|s| s.group_id == group_a));

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
            observed(CHOICE_A, CHOICE_A_RECT, BlockRole::Choice, 34),
            observed(CHOICE_B, CHOICE_B_RECT, BlockRole::Choice, 235),
        ],
        now,
    );
    assert!(fences(&effects).is_empty());
    let present = plans(&effects);
    assert_eq!(present.len(), 1);
    assert_eq!(present[0].items.len(), 4);
    assert!(engine
        .slots()
        .iter()
        .filter(|s| s.role == BlockRole::Choice)
        .all(|s| s.group_id == group_a));

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
            observed(CHOICE_B, CHOICE_B_RECT, BlockRole::Choice, 235),
        ],
        now,
    );
    assert!(engine
        .slots()
        .iter()
        .filter(|s| s.role == BlockRole::Choice)
        .all(|s| s.absent_streak == 0));
    assert!(plans(&effects).is_empty());
    assert!(engine
        .slots()
        .iter()
        .any(|s| s.id == choice_ids[0]));

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
            observed(CHOICE_A, CHOICE_A_RECT, BlockRole::Choice, 34),
        ],
        now,
    );
    assert!(plans(&effects).is_empty());
    assert_eq!(
        engine
            .slots()
            .iter()
            .filter(|s| s.role == BlockRole::Choice)
            .count(),
        2
    );

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
        ],
        now,
    );
    assert_eq!(
        engine
            .slots()
            .iter()
            .filter(|s| s.role == BlockRole::Choice)
            .count(),
        2
    );
    assert!(plans(&effects).is_empty());
    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
        ],
        now,
    );
    assert_eq!(
        engine
            .slots()
            .iter()
            .filter(|s| s.role == BlockRole::Choice)
            .count(),
        0
    );
    assert_eq!(plans(&effects).len(), 1);
    assert!(engine
        .slots()
        .iter()
        .all(|s| s.role != BlockRole::Choice));

    let effects = dispatch(
        &mut engine,
        vec![
            observed(CHOICE_A, CHOICE_A_RECT, BlockRole::Choice, 235),
            observed(CHOICE_B, CHOICE_B_RECT, BlockRole::Choice, 34),
        ],
        now,
    );
    let new_pending = fences(&effects);
    let new_group = requests(&effects)[0].group_id;
    assert!(new_group.is_some());
    assert_ne!(new_group, group_a);
    assert_eq!(requests(&effects)[1].group_id, new_group);
    assert_eq!(engine.slots().len(), 4);

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
        ],
        now,
    );
    assert_eq!(
        engine
            .slots()
            .iter()
            .filter(|s| s.group_id == new_group)
            .count(),
        2
    );
    assert!(plans(&effects).is_empty());

    let effects = dispatch(
        &mut engine,
        vec![
            observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
            observed("Choose an answer", PROMPT_RECT, BlockRole::Prompt, 10),
        ],
        now,
    );
    assert!(engine
        .slots()
        .iter()
        .all(|s| s.group_id != new_group));
    let mut cancelled = cancels(&effects);
    let mut expected = new_pending.clone();
    let key = |fence: &Fence| (fence.epoch.0, fence.slot_id.0, fence.content_rev.0);
    cancelled.sort_by_key(key);
    expected.sort_by_key(key);
    assert_eq!(cancelled, expected);
    assert_eq!(engine.slots().len(), 2);
    assert!(engine
        .slots()
        .iter()
        .all(|s| s.role != BlockRole::Choice));
    let _: Option<GroupId> = new_group;
}

#[test]
fn property_5_window_moves_translate_and_resizes_reset_epoch() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(base_config());
    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
        now,
    );
    let fence = fences(&effects)[0];
    complete(&mut engine, fence, DIGEST_A, now);
    let before = engine.slots()[0].content.displayed().unwrap().placed;

    let effects = engine.step(
        EngineEvent::WindowMoved {
            scan_offset: (40, 50),
            mon_w: 1920,
            mon_h: 1080,
        },
        now,
    );
    assert!(fences(&effects).is_empty());
    assert!(cancels(&effects).is_empty());
    let moved = plans(&effects);
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].scan_offset, (40, 50));
    assert_eq!(moved[0].items.len(), 1);
    assert_eq!(moved[0].items[0].src_left_mon, 140);
    assert_eq!(moved[0].items[0].src_top_mon, 450);
    assert_eq!(moved[0].items[0].pos_x, before.pos_x + 30);
    assert_eq!(moved[0].items[0].pos_y, before.pos_y + 30);
    assert_eq!(
        moved[0].source_obstacles,
        vec![rect(140, 450, DIALOGUE_A_RECT.2, DIALOGUE_A_RECT.3)]
    );
    let after = engine.slots()[0].content.displayed().unwrap().placed;
    assert_eq!(after.pos_x, before.pos_x + 30);
    assert_eq!(after.pos_y, before.pos_y + 30);

    let same = engine.step(
        EngineEvent::WindowMoved {
            scan_offset: (40, 50),
            mon_w: 1920,
            mon_h: 1080,
        },
        now,
    );
    assert!(same.is_empty());

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_B, DIALOGUE_B_RECT, BlockRole::Dialogue, 20)],
        now,
    );
    let pending = fences(&effects)[0];
    let old_epoch = engine.epoch();
    let effects = engine.step(
        EngineEvent::WindowResized {
            scan_offset: (-50, -60),
            scan_w: 1024,
            scan_h: 768,
            mon_w: 1920,
            mon_h: 1080,
        },
        now,
    );
    assert_eq!(engine.epoch(), Epoch(old_epoch.0 + 1));
    assert!(engine.slots().is_empty());
    let epoch_cancels: Vec<Epoch> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::CancelEpoch(epoch) => Some(*epoch),
            _ => None,
        })
        .collect();
    assert_eq!(epoch_cancels, vec![old_epoch]);
    let resized = plans(&effects);
    assert_eq!(resized.len(), 1);
    assert_eq!(resized[0].epoch, engine.epoch().0);
    assert_eq!(resized[0].scan_offset, (-50, -60));
    assert!(resized[0].items.is_empty());

    assert!(complete(&mut engine, pending, "OLD_EPOCH", now).is_empty());
    let stale_obs = engine.step(
        EngineEvent::OcrObserved {
            epoch: old_epoch,
            blocks: vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
            viewport_w: 1024,
            viewport_h: 768,
        },
        now,
    );
    assert!(stale_obs.is_empty());
    assert!(engine.slots().is_empty());

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_B, DIALOGUE_B_RECT, BlockRole::Dialogue, 10)],
        now,
    );
    let fresh = fences(&effects)[0];
    assert_eq!(fresh.epoch, engine.epoch());
    let committed = complete(&mut engine, fresh, DIGEST_B, now);
    assert_eq!(plans(&committed).len(), 1);
    assert_eq!(displayed_translation(&engine.slots()[0]), Some(DIGEST_B));
}

#[test]
fn property_6_present_plans_only_change_and_fold_visibility() {
    let now = Instant::now();
    let mut config = base_config();
    config.occlusion_mode = OcclusionMode::Hide;
    let mut engine = SceneEngine::new(config);
    assert!(engine.step(EngineEvent::Tick, now).is_empty());
    assert!(dispatch(&mut engine, vec![], now).is_empty());

    let effects = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
        now,
    );
    let fence = fences(&effects)[0];
    let committed = complete(&mut engine, fence, DIGEST_A, now);
    let present = plans(&committed);
    assert_eq!(present.len(), 1);
    assert!(present[0].visible);
    assert_eq!(present[0].items.len(), 1);
    assert_eq!(present[0].epoch, engine.epoch().0);

    let repeated = dispatch(
        &mut engine,
        vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
        now,
    );
    assert!(plans(&repeated).is_empty());
    assert!(dispatch(&mut engine, vec![], now).is_empty());

    let paused = engine.step(EngineEvent::PausedChanged { paused: true }, now);
    let present = plans(&paused);
    assert_eq!(present.len(), 1);
    assert!(!present[0].visible);
    assert_eq!(present[0].items.len(), 1);
    assert!(engine
        .step(EngineEvent::PausedChanged { paused: true }, now)
        .iter()
        .all(|effect| !matches!(effect, EngineEffect::Present(_))));
    let resumed = engine.step(EngineEvent::PausedChanged { paused: false }, now);
    let present = plans(&resumed);
    assert_eq!(present.len(), 1);
    assert!(present[0].visible);

    let occluded = engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![rect(0, 0, 80, 80)],
            target_focused: true,
        },
        now,
    );
    let present = plans(&occluded);
    assert_eq!(present.len(), 1);
    assert!(!present[0].visible);
    assert_eq!(present[0].occluding_rects, vec![rect(0, 0, 80, 80)]);
    let repeated_occlusion = engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![rect(0, 0, 80, 80)],
            target_focused: true,
        },
        now,
    );
    assert!(plans(&repeated_occlusion).is_empty());
    let unfocused = engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![],
            target_focused: false,
        },
        now,
    );
    let present = plans(&unfocused);
    assert_eq!(present.len(), 1);
    assert!(!present[0].visible);
    let focused = engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![],
            target_focused: true,
        },
        now,
    );
    let present = plans(&focused);
    assert_eq!(present.len(), 1);
    assert!(present[0].visible);

    let mut clip = base_config();
    clip.occlusion_mode = OcclusionMode::Clip;
    let mut clip_engine = SceneEngine::new(clip);
    let effects = dispatch(
        &mut clip_engine,
        vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
        now,
    );
    let fence = fences(&effects)[0];
    complete(&mut clip_engine, fence, DIGEST_A, now);
    let effects = clip_engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![rect(200, 200, 100, 100)],
            target_focused: false,
        },
        now,
    );
    let present = plans(&effects);
    assert_eq!(present.len(), 1);
    assert!(present[0].visible);
    assert_eq!(present[0].occluding_rects, vec![rect(200, 200, 100, 100)]);

    let mut off = base_config();
    off.occlusion_mode = OcclusionMode::Off;
    let mut off_engine = SceneEngine::new(off);
    let effects = off_engine.step(
        EngineEvent::OcclusionChanged {
            occluding_rects: vec![rect(0, 0, 50, 50)],
            target_focused: false,
        },
        now,
    );
    assert!(plans(&effects).is_empty());
    assert!(!off_engine.is_paused());
}

fn pick_non_pending_fence(
    history: &[Fence],
    current: &HashSet<Fence>,
    current_epoch: Epoch,
    slot_id: SlotId,
    older_than: Option<ContentRev>,
) -> Option<Fence> {
    history.iter().rev().copied().find(|fence| {
        !current.contains(fence)
            && fence.slot_id == slot_id
            && match older_than {
                Some(limit) => fence.epoch == current_epoch && fence.content_rev < limit,
                None => fence.epoch < current_epoch,
            }
    })
}

#[test]
fn seeded_property_fuzz_covers_required_streams_and_invariants() {
    assert!(SEQUENCE_COUNT >= 500);
    let base_now = Instant::now();
    let mut coverage = Coverage::default();

    for sequence in 0..SEQUENCE_COUNT {
        let mut rng = Rng::new(0x5eed_0000_u64.wrapping_add(sequence as u64 * 0x9e37_79b9));
        let mut config = base_config();
        config.occlusion_mode = match sequence % 3 {
            0 => OcclusionMode::Off,
            1 => OcclusionMode::Clip,
            _ => OcclusionMode::Hide,
        };
        config.scan_offset = SCAN_OFFSETS[rng.range(SCAN_OFFSETS.len())];
        config.absence_threshold = 1 + rng.range(3) as u32;
        config.choice_absence_threshold = 1 + rng.range(3) as u32;
        config.retry_backoff = Duration::from_millis(25);
        let mut engine = SceneEngine::new(config.clone());
        let mut last_plan = initial_plan(&config);
        let mut seen_fences: HashSet<Fence> = HashSet::new();
        let mut fence_history: Vec<Fence> = Vec::new();
        let mut now = base_now;
        let mut paused = false;
        let mut force_tick_next = false;

        let seed_effects = dispatch(
            &mut engine,
            vec![
                observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10),
                observed(DIALOGUE_B, DIALOGUE_B_RECT, BlockRole::Dialogue, 11),
            ],
            now,
        );
        let seed_fences = fences(&seed_effects);
        assert_eq!(seed_fences.len(), 2);
        for fence in seed_fences {
            assert!(seen_fences.insert(fence));
            fence_history.push(fence);
            let effects = complete(&mut engine, fence, &format!("SEED:{fence:?}"), now);
            if let Some(plan) = plans(&effects).first() {
                last_plan = (*plan).clone();
            }
        }

        let step_count = STEPS_MIN + rng.range(STEPS_MAX - STEPS_MIN + 1);
        for _ in 0..step_count {
            now += Duration::from_millis(50);
            let pre_slots = engine.slots().to_vec();
            let pre_epoch = engine.epoch();
            let pre_ids: HashSet<SlotId> = pre_slots.iter().map(|slot| slot.id).collect();
            let pending_fences: Vec<Fence> = pre_slots
                .iter()
                .filter_map(|slot| slot.content.pending().map(|pending| pending.fence))
                .collect();
            let pending_set: HashSet<Fence> = pending_fences.iter().copied().collect();
            let pre_choice_count = pre_slots
                .iter()
                .filter(|slot| slot.role == BlockRole::Choice)
                .count();
            let mut was_fragment_step = false;
            let mut fragment_target: Option<(SlotId, Option<Fence>, Option<String>)> = None;
            let mut was_choice_toggle = false;
            let mut failed_empty_for_retry = false;

            let op = if force_tick_next {
                force_tick_next = false;
                97
            } else {
                rng.range(100)
            };

            let event = match op {
                0..6 => {
                    coverage.malformed_ocr += 1;
                    let junk = ["", "…", "???", "\u{200b}", "###", "。、"];
                    let text = junk[rng.range(junk.len())];
                    let role = match rng.range(3) {
                        0 => BlockRole::Dialogue,
                        1 => BlockRole::Choice,
                        _ => BlockRole::Prompt,
                    };
                    let size = if role == BlockRole::Choice {
                        CHOICE_A_RECT
                    } else {
                        DIALOGUE_A_RECT
                    };
                    ocr_event(&engine, vec![observed(text, size, role, 30)])
                }
                6..15 => {
                    coverage.empty_ocr += 1;
                    ocr_event(&engine, vec![])
                }
                15..27 => {
                    let fragment_options: Vec<(&str, &str)> = pre_slots
                        .iter()
                        .filter_map(|slot| {
                            let source = slot_source_text(slot)?;
                            if source.contains(FRAGMENT_A) {
                                Some((FRAGMENT_A, source))
                            } else if source.contains(FRAGMENT_B) {
                                Some((FRAGMENT_B, source))
                            } else {
                                None
                            }
                        })
                        .collect();
                    if let Some((fragment, _)) = fragment_options
                        .get(rng.range(fragment_options.len().max(1)))
                        .copied()
                    {
                        let slot = pre_slots
                            .iter()
                            .find(|slot| {
                                slot_source_text(slot)
                                    .is_some_and(|source| source.contains(fragment))
                            })
                            .unwrap();
                        if fragment == FRAGMENT_A {
                            coverage.dimmed_if_i_do += 1;
                        } else {
                            coverage.dimmed_ime_to_depart += 1;
                        }
                        coverage.truncated_ocr += 1;
                        let mut fragment_block = block(fragment, DIALOGUE_A_RECT);
                        fragment_block.left = slot.rect.left;
                        fragment_block.top = slot.rect.top;
                        fragment_block.right = slot.rect.left + (slot.rect.width() * 2 / 3).max(40);
                        fragment_block.bottom = slot.rect.bottom;
                        fragment_block.avg_line_height = slot.rect.height().max(12);
                        was_fragment_step = true;
                        fragment_target = Some((
                            slot.id,
                            slot.content.pending().map(|pending| pending.fence),
                            slot.content
                                .displayed()
                                .map(|displayed| displayed.translation.clone()),
                        ));
                        ocr_event(
                            &engine,
                            vec![ObservedBlock {
                                block: fragment_block,
                                role: slot.role,
                                style: style_for(slot.role, 25),
                                speaker: None,
                            }],
                        )
                    } else {
                        coverage.truncated_ocr += 1;
                        ocr_event(
                            &engine,
                            vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
                        )
                    }
                }
                27..36 => {
                    coverage.jitter_ocr += 1;
                    let target = rect(
                        DIALOGUE_A_RECT.0,
                        DIALOGUE_A_RECT.1,
                        DIALOGUE_A_RECT.2,
                        DIALOGUE_A_RECT.3,
                    );
                    let source = pre_slots
                        .iter()
                        .find(|slot| boxes_overlap(slot.rect, target, 0))
                        .and_then(slot_source_text)
                        .unwrap_or(DIALOGUE_A)
                        .to_string();
                    let dx = rng.range(7) as i32 - 3;
                    let dy = rng.range(7) as i32 - 3;
                    let size = (
                        DIALOGUE_A_RECT.0 + dx,
                        DIALOGUE_A_RECT.1 + dy,
                        DIALOGUE_A_RECT.2,
                        DIALOGUE_A_RECT.3,
                    );
                    ocr_event(
                        &engine,
                        vec![observed(&source, size, BlockRole::Dialogue, 40)],
                    )
                }
                36..45 => {
                    let text = if rng.chance(1, 2) {
                        DIALOGUE_A
                    } else {
                        DIALOGUE_C
                    };
                    let tag = 45 + rng.range(4) as u8;
                    ocr_event(
                        &engine,
                        vec![observed(text, DIALOGUE_A_RECT, BlockRole::Dialogue, tag)],
                    )
                }
                45..57 => {
                    let selected = rng.range(2);
                    let tag_a = if selected == 0 { 235 } else { 34 };
                    let tag_b = if selected == 1 { 235 } else { 34 };
                    let choice_a_ready = pre_slots.iter().any(|slot| {
                        slot.role == BlockRole::Choice
                            && slot_source_text(slot) == Some(CHOICE_A)
                            && boxes_overlap(
                                slot.rect,
                                rect(
                                    CHOICE_A_RECT.0,
                                    CHOICE_A_RECT.1,
                                    CHOICE_A_RECT.2,
                                    CHOICE_A_RECT.3,
                                ),
                                0,
                            )
                    });
                    let choice_b_ready = pre_slots.iter().any(|slot| {
                        slot.role == BlockRole::Choice
                            && slot_source_text(slot) == Some(CHOICE_B)
                            && boxes_overlap(
                                slot.rect,
                                rect(
                                    CHOICE_B_RECT.0,
                                    CHOICE_B_RECT.1,
                                    CHOICE_B_RECT.2,
                                    CHOICE_B_RECT.3,
                                ),
                                0,
                            )
                    });
                    if choice_a_ready && choice_b_ready {
                        coverage.choice_toggle += 1;
                        was_choice_toggle = true;
                    } else {
                        coverage.choice_open += 1;
                    }
                    ocr_event(
                        &engine,
                        vec![
                            observed(CHOICE_A, CHOICE_A_RECT, BlockRole::Choice, tag_a),
                            observed(CHOICE_B, CHOICE_B_RECT, BlockRole::Choice, tag_b),
                        ],
                    )
                }
                57..62 => ocr_event(
                    &engine,
                    vec![observed(DIALOGUE_A, DIALOGUE_A_RECT, BlockRole::Dialogue, 10)],
                ),
                62..70 => {
                    coverage.window_move += 1;
                    let offset = SCAN_OFFSETS[rng.range(SCAN_OFFSETS.len())];
                    EngineEvent::WindowMoved {
                        scan_offset: offset,
                        mon_w: config.mon_w,
                        mon_h: config.mon_h,
                    }
                }
                70..76 => {
                    coverage.window_resize += 1;
                    let size = RESIZES[rng.range(RESIZES.len())];
                    let index = rng.range(SCAN_OFFSETS.len());
                    EngineEvent::WindowResized {
                        scan_offset: SCAN_OFFSETS[index],
                        scan_w: size.0,
                        scan_h: size.1,
                        mon_w: size.2,
                        mon_h: size.3,
                    }
                }
                76..84 => {
                    if let Some(fence) = pending_fences.get(rng.range(pending_fences.len().max(1)))
                    {
                        let source = pre_slots
                            .iter()
                            .find(|slot| slot.content.pending().map(|p| p.fence) == Some(*fence))
                            .and_then(|slot| slot.content.pending())
                            .map(|pending| pending.source.raw_text.clone())
                            .unwrap_or_default();
                        EngineEvent::TranslationCompleted {
                            fence: *fence,
                            translation: format!("TX:{source}"),
                            speaker: None,
                        }
                    } else {
                        let fence = Fence {
                            epoch: pre_epoch,
                            slot_id: SlotId(900_000 + sequence as u64),
                            content_rev: ContentRev(0),
                        };
                        EngineEvent::TranslationCompleted {
                            fence,
                            translation: "STALE_NO_PENDING".to_string(),
                            speaker: None,
                        }
                    }
                }
                84..88 => {
                    coverage.stale_fence += 1;
                    let current_epoch = engine.epoch();
                    let preferred = pending_fences.first().copied().map(|_| {
                        fence_history
                            .iter()
                            .rev()
                            .copied()
                            .find(|old| !pending_set.contains(old) && old.epoch < current_epoch)
                    });
                    let fence = preferred
                        .flatten()
                        .or_else(|| {
                            fence_history.iter().rev().copied().find(|old| {
                                !pending_set.contains(old) && old.epoch < current_epoch
                            })
                        })
                        .unwrap_or(Fence {
                            epoch: Epoch(current_epoch.0),
                            slot_id: SlotId(999_999),
                            content_rev: ContentRev(0),
                        });
                    EngineEvent::TranslationCompleted {
                        fence,
                        translation: "STALE".to_string(),
                        speaker: None,
                    }
                }
                88..91 => {
                    coverage.out_of_order_fence += 1;
                    let current_epoch = engine.epoch();
                    let pending_slot = pre_slots
                        .iter()
                        .find(|slot| slot.content.pending().is_some())
                        .and_then(|slot| {
                            slot.content
                                .pending()
                                .map(|pending| (slot.id, pending.fence.content_rev))
                        });
                    let fence = pending_slot
                        .and_then(|(slot_id, limit)| {
                            pick_non_pending_fence(
                                &fence_history,
                                &pending_set,
                                current_epoch,
                                slot_id,
                                Some(limit),
                            )
                        })
                        .or_else(|| {
                            pending_slot.map(|(slot_id, limit)| Fence {
                                epoch: current_epoch,
                                slot_id,
                                content_rev: ContentRev(limit.0.saturating_sub(1)),
                            })
                        })
                        .unwrap_or(Fence {
                            epoch: current_epoch,
                            slot_id: SlotId(888_888),
                            content_rev: ContentRev(0),
                        });
                    EngineEvent::TranslationCompleted {
                        fence,
                        translation: "OUT_OF_ORDER".to_string(),
                        speaker: None,
                    }
                }
                91..95 => {
                    coverage.failed_translation += 1;
                    let pending_with_displayed = pre_slots
                        .iter()
                        .filter(|slot| {
                            slot.content.displayed().is_some() && slot.content.pending().is_some()
                        })
                        .filter_map(|slot| slot.content.pending().map(|pending| pending.fence))
                        .collect::<Vec<_>>();
                    let chosen = if !pending_with_displayed.is_empty() && rng.chance(2, 3) {
                        let list = pending_with_displayed;
                        Some(list[rng.range(list.len())])
                    } else if !pending_fences.is_empty() {
                        Some(pending_fences[rng.range(pending_fences.len())])
                    } else {
                        None
                    };
                    if let Some(fence) = chosen {
                        let displayed_before = pre_slots
                            .iter()
                            .find(|slot| slot.content.pending().map(|p| p.fence) == Some(fence))
                            .is_some_and(|slot| slot.content.displayed().is_some());
                        if displayed_before {
                            coverage.failed_replacement += 1;
                        } else {
                            failed_empty_for_retry = true;
                        }
                        EngineEvent::TranslationFailed {
                            fence,
                            reason: "injected".to_string(),
                        }
                    } else {
                        EngineEvent::TranslationFailed {
                            fence: Fence {
                                epoch: pre_epoch,
                                slot_id: SlotId(777_777),
                                content_rev: ContentRev(0),
                            },
                            reason: "injected_stale".to_string(),
                        }
                    }
                }
                95..97 => {
                    paused = !paused;
                    if paused {
                        coverage.pause += 1;
                    } else {
                        coverage.resume += 1;
                    }
                    EngineEvent::PausedChanged { paused }
                }
                97..99 => EngineEvent::Tick,
                _ => {
                    coverage.occlusion += 1;
                    let rects = match rng.range(4) {
                        0 => vec![],
                        1 => vec![rect(120, 420, 90, 40)],
                        2 => vec![rect(100, 150, 60, 60)],
                        _ => vec![rect(0, 0, 30, 30), rect(100, 300, 120, 80)],
                    };
                    EngineEvent::OcclusionChanged {
                        occluding_rects: rects,
                        target_focused: rng.chance(1, 2),
                    }
                }
            };

            let matched_pending = match &event {
                EngineEvent::TranslationCompleted { fence, .. }
                | EngineEvent::TranslationFailed { fence, .. } => pre_slots
                    .iter()
                    .find(|slot| slot.content.pending().map(|p| p.fence) == Some(*fence))
                    .map(|slot| slot.id),
                _ => None,
            };

            let effects = engine.step(event.clone(), now);
            assert!(engine.slots().len() < 64);
            let post_ids: HashSet<SlotId> = engine.slots().iter().map(|slot| slot.id).collect();
            assert_eq!(post_ids.len(), engine.slots().len());

            let emitted_plans = plans(&effects);
            assert!(emitted_plans.len() <= 1, "at most one Present per step");
            if let Some(plan) = emitted_plans.first() {
                assert_ne!(**plan, last_plan, "Present only when plan changes");
                assert_eq!(plan.epoch, engine.epoch().0);
                last_plan = (*plan).clone();
            }

            if matches!(
                event,
                EngineEvent::TranslationCompleted { .. } | EngineEvent::TranslationFailed { .. }
            ) && matched_pending.is_none()
            {
                assert!(effects.is_empty(), "stale or foreign fence must be a no-op");
            }

            if let EngineEvent::TranslationCompleted { fence, translation, .. } = &event {
                if matched_pending.is_some() {
                    let trimmed = translation.trim();
                    if trimmed.is_empty() {
                        let post_slot = engine
                            .slots()
                            .iter()
                            .find(|slot| slot.content.pending().map(|p| p.fence) == Some(*fence));
                        assert!(post_slot.is_none());
                    } else {
                        let post_slot = engine
                            .slots()
                            .iter()
                            .find(|slot| {
                                pre_slots
                                    .iter()
                                    .any(|pre| pre.id == slot.id
                                        && pre.content.pending().map(|p| p.fence) == Some(*fence))
                            })
                            .expect("matching pending slot must survive completion");
                        assert_eq!(displayed_translation(post_slot), Some(trimmed));
                    }
                }
            }

            if let EngineEvent::TranslationFailed { fence: _, .. } = &event {
                if let Some(slot_id) = matched_pending {
                    let post_slot = engine
                        .slots()
                        .iter()
                        .find(|slot| slot.id == slot_id)
                        .expect("failed pending slot must survive");
                    let pre = pre_slots.iter().find(|slot| slot.id == slot_id).unwrap();
                    assert_eq!(
                        displayed_translation(post_slot),
                        pre.content.displayed().map(|d| d.translation.as_str())
                    );
                    assert!(post_slot.content.pending().is_none());
                    if pre.content.displayed().is_some() {
                        assert!(matches!(post_slot.content, SlotContent::Stable(_)));
                    } else if post_slot.content.displayed().is_none() {
                        assert!(matches!(post_slot.content, SlotContent::Failed { .. }));
                    }
                }
            }

            let committed_fence = match &event {
                EngineEvent::TranslationCompleted { fence, translation, .. }
                    if matched_pending.is_some() && !translation.trim().is_empty() =>
                {
                    Some((*fence, translation.trim()))
                }
                _ => None,
            };
            for pre in &pre_slots {
                let Some(post) = engine.slots().iter().find(|slot| slot.id == pre.id) else {
                    continue;
                };
                if let Some(pre_displayed) = pre.content.displayed() {
                    let post_displayed = post
                        .content
                        .displayed()
                        .expect("displayed content must never disappear while slot survives");
                    if post_displayed.translation != pre_displayed.translation {
                        let (fence, translation) =
                            committed_fence.expect("translation may change only on matching commit");
                        assert_eq!(
                            pre.content.pending().map(|pending| pending.fence),
                            Some(fence)
                        );
                        assert_eq!(post_displayed.translation, translation);
                    }
                } else if let Some(post_displayed) = post.content.displayed() {
                    let (fence, translation) =
                        committed_fence.expect("display may appear only on matching commit");
                    assert_eq!(
                        pre.content.pending().map(|pending| pending.fence),
                        Some(fence)
                    );
                    assert_eq!(post_displayed.translation, translation);
                }
            }

            let removed: Vec<&SceneSlot> = pre_slots
                .iter()
                .filter(|slot| !post_ids.contains(&slot.id))
                .collect();
            if !removed.is_empty() {
                match &event {
                    EngineEvent::WindowResized { .. } => {
                        assert!(engine.slots().is_empty());
                    }
                    EngineEvent::OcrObserved { epoch, .. } => {
                        assert!(*epoch >= pre_epoch);
                        for slot in &removed {
                            let threshold = if slot.group_id.is_some() {
                                engine.config().choice_absence_threshold.max(1)
                            } else {
                                engine.config().absence_threshold.max(1)
                            };
                            assert!(
                                slot.absent_streak + 1 >= threshold,
                                "slot evicted below absence threshold"
                            );
                        }
                        let pre_groups: HashSet<GroupId> =
                            pre_slots.iter().filter_map(|slot| slot.group_id).collect();
                        for group in pre_groups {
                            let pre_members: Vec<&SceneSlot> = pre_slots
                                .iter()
                                .filter(|slot| slot.group_id == Some(group))
                                .collect();
                            let survived = pre_members
                                .iter()
                                .filter(|slot| post_ids.contains(&slot.id))
                                .count();
                            assert!(
                                survived == 0 || survived == pre_members.len(),
                                "choice group must evict atomically"
                            );
                        }
                    }
                    _ => panic!("only OCR observations and window resizes may remove slots"),
                }
            }
            if post_ids.iter().any(|id| !pre_ids.contains(id)) {
                assert!(
                    matches!(event, EngineEvent::OcrObserved { .. }),
                    "only OCR observations may spawn slots"
                );
            }

            for effect in &effects {
                match effect {
                    EngineEffect::RequestTranslation(request) => {
                        assert_eq!(request.fence.epoch, engine.epoch());
                        assert!(
                            seen_fences.insert(request.fence),
                            "translation fences must be unique"
                        );
                        fence_history.push(request.fence);
                        let slot = engine
                            .slots()
                            .iter()
                            .find(|slot| slot.id == request.fence.slot_id)
                            .expect("requested slot must exist");
                        assert_eq!(
                            slot.content.pending().map(|pending| pending.fence),
                            Some(request.fence)
                        );
                    }
                    EngineEffect::CancelTranslation(fence) => {
                        assert!(seen_fences.contains(fence));
                        assert!(engine.slots().iter().all(|slot| {
                            slot.content.pending().map(|pending| pending.fence) != Some(*fence)
                        }));
                    }
                    EngineEffect::CancelEpoch(epoch) => {
                        assert!(matches!(event, EngineEvent::WindowResized { .. }));
                        assert_eq!(*epoch, pre_epoch);
                        assert!(engine.epoch().0 > pre_epoch.0);
                    }
                    EngineEffect::Present(_) | EngineEffect::RecordTurn { .. } => {}
                }
            }

            if was_fragment_step {
                assert!(fences(&effects).is_empty());
                assert!(engine.slots().len() <= pre_slots.len());
                let (target_id, target_pending, target_displayed) = fragment_target.unwrap();
                let target = engine
                    .slots()
                    .iter()
                    .find(|slot| slot.id == target_id)
                    .expect("fragment target slot must never be evicted");
                assert_eq!(target.absent_streak, 0);
                assert_eq!(target.content.pending().map(|pending| pending.fence), target_pending);
                assert_eq!(
                    target
                        .content
                        .displayed()
                        .map(|displayed| displayed.translation.clone()),
                    target_displayed
                );
                if let Some(pending) = target_pending {
                    assert!(!cancels(&effects).contains(&pending));
                }
            }
            if was_choice_toggle {
                assert!(fences(&effects).is_empty());
            }
            if pre_choice_count > 0 {
                let post_choice_count = engine
                    .slots()
                    .iter()
                    .filter(|slot| slot.role == BlockRole::Choice)
                    .count();
                if post_choice_count == 0 && matches!(event, EngineEvent::OcrObserved { .. }) {
                    coverage.choice_close += 1;
                }
            }
            if failed_empty_for_retry {
                force_tick_next = true;
            }
            if force_tick_next && matches!(event, EngineEvent::Tick) {
                force_tick_next = false;
                if !fences(&effects).is_empty() {
                    coverage.retry_request += 1;
                }
            } else if !matches!(event, EngineEvent::Tick)
                && matches!(event, EngineEvent::TranslationFailed { .. })
                && !failed_empty_for_retry
            {
                force_tick_next = false;
            }
            if matches!(event, EngineEvent::Tick) && !fences(&effects).is_empty() {
                coverage.retry_request += 1;
            }
            if let Some(plan) = plans(&effects).first() {
                last_plan = (*plan).clone();
            }
        }
        assert!(engine.slots().len() < 64);
    }

    assert!(coverage.malformed_ocr > 0, "{coverage:?}");
    assert!(coverage.empty_ocr > 0, "{coverage:?}");
    assert!(coverage.truncated_ocr > 0, "{coverage:?}");
    assert!(coverage.jitter_ocr > 0, "{coverage:?}");
    assert!(coverage.dimmed_if_i_do > 0, "{coverage:?}");
    assert!(coverage.dimmed_ime_to_depart > 0, "{coverage:?}");
    assert!(coverage.choice_open > 0, "{coverage:?}");
    assert!(coverage.choice_toggle > 0, "{coverage:?}");
    assert!(coverage.choice_close > 0, "{coverage:?}");
    assert!(coverage.window_move > 0, "{coverage:?}");
    assert!(coverage.window_resize > 0, "{coverage:?}");
    assert!(coverage.stale_fence > 0, "{coverage:?}");
    assert!(coverage.out_of_order_fence > 0, "{coverage:?}");
    assert!(coverage.failed_translation > 0, "{coverage:?}");
    assert!(coverage.failed_replacement > 0, "{coverage:?}");
    assert!(coverage.retry_request > 0, "{coverage:?}");
    assert!(coverage.pause > 0, "{coverage:?}");
    assert!(coverage.resume > 0, "{coverage:?}");
    assert!(coverage.occlusion > 0, "{coverage:?}");
    let _: HashMap<(), ()> = HashMap::new();
}
