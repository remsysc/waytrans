use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
use waytrans_core::identity::{classify_observation, is_ocr_fragment_of_source, ObservationRelation};
use waytrans_core::runtime::{LiveSession, LiveSessionConfig, TranslationOutput, TranslationWorker};
use waytrans_core::scene::{ObservedBlock, PresentationStyle, SlotContent};
use waytrans_core::types::{
    CaptureTrust, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrEngine, OcrLine, OverlayPresenter,
    Rect, RenderPlan, Result, ScreenCapture,
};
use waytrans_core::vn_layout::BlockRole;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OcrMode {
    Full,
    Empty,
    LeftPrefix,
}

#[derive(Clone)]
struct TextRegion {
    text: String,
    rect: Rect,
    bg: [u8; 3],
    fg: [u8; 3],
    visible: bool,
    /// Choice/menu regions stay readable while the dialogue region dims.
    follows_ocr_mode: bool,
}

struct Scene {
    width: u32,
    height: u32,
    base_bg: [u8; 3],
    regions: Vec<TextRegion>,
    ocr_mode: OcrMode,
    overlay_visible: bool,
    overlay_rects: Vec<Rect>,
    renders: Vec<Vec<String>>,
    render_rects: Vec<Vec<(i32, i32, i32, i32)>>,
    visibility_events: Vec<bool>,
    previous_visible: bool,
    partial_prefix_lines: usize,
    box_pads: (i32, i32, i32, i32),
}

impl Scene {
    fn persona3_dialogue() -> Self {
        Self {
            width: 1166,
            height: 422,
            base_bg: [70, 92, 96],
            regions: vec![TextRegion {
                text: "それでは、早く出発しましょう。".into(),
                rect: Rect::from_xywh(300, 230, 520, 36),
                bg: [52, 54, 130],
                fg: [232, 232, 240],
                visible: true,
                follows_ocr_mode: true,
            }],
            ocr_mode: OcrMode::Full,
            overlay_visible: true,
            overlay_rects: Vec::new(),
            renders: Vec::new(),
            render_rects: Vec::new(),
            visibility_events: Vec::new(),
            previous_visible: true,
            partial_prefix_lines: 0,
            box_pads: (-150, -80, 420, 90),
        }
    }

    fn dim_dialogue_box(&mut self, factor: f32) {
        let reg = &mut self.regions[0];
        for c in 0..3 {
            reg.bg[c] = (reg.bg[c] as f32 * factor).round() as u8;
            reg.fg[c] = (reg.fg[c] as f32 * factor).round() as u8;
        }
    }

    fn render_frame(&self, include_overlay: bool) -> Frame {
        let w = self.width as usize;
        let h = self.height as usize;
        let mut rgb = vec![0u8; w * h * 3];
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&self.base_bg);
        }
        let fill = |buf: &mut [u8], r: Rect, color: [u8; 3]| {
            let x0 = r.left.clamp(0, w as i32) as usize;
            let x1 = r.right.clamp(0, w as i32) as usize;
            let y0 = r.top.clamp(0, h as i32) as usize;
            let y1 = r.bottom.clamp(0, h as i32) as usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = (y * w + x) * 3;
                    buf[idx..idx + 3].copy_from_slice(&color);
                }
            }
        };
        for reg in &self.regions {
            if !reg.visible {
                continue;
            }
            let box_rect = Rect {
                left: reg.rect.left + self.box_pads.0,
                top: reg.rect.top + self.box_pads.1,
                right: reg.rect.right + self.box_pads.2,
                bottom: reg.rect.bottom + self.box_pads.3,
            };
            fill(&mut rgb, box_rect, reg.bg);
            let mut x = reg.rect.left + 4;
            while x + 10 < reg.rect.right {
                fill(
                    &mut rgb,
                    Rect::from_xywh(x, reg.rect.top + 6, 8, reg.rect.height() - 12),
                    reg.fg,
                );
                x += 18;
            }
        }
        if include_overlay && self.overlay_visible {
            for r in &self.overlay_rects {
                fill(&mut rgb, *r, [18, 22, 32]);
                let stripe =
                    Rect::from_xywh(r.left + 10, r.top + 10, (r.width() - 20).max(4), 8);
                fill(&mut rgb, stripe, [242, 245, 252]);
            }
        }
        Frame::new(self.width, self.height, rgb)
    }
}

struct SceneCapture {
    state: Arc<Mutex<Scene>>,
}

impl ScreenCapture for SceneCapture {
    fn capture(&mut self) -> Result<Frame> {
        let st = self.state.lock().unwrap();
        Ok(st.render_frame(false))
    }

    fn capture_fresh(&mut self, _timeout: Duration) -> Result<Frame> {
        self.capture()
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.state.lock().unwrap();
        (0, 0, st.width, st.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.state.lock().unwrap();
        (0, 0, st.width, st.height)
    }

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }
}

struct SceneOverlay {
    state: Arc<Mutex<Scene>>,
}

impl OverlayPresenter for SceneOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        st.overlay_visible = plan.visible;
        if plan.visible != st.previous_visible {
            st.previous_visible = plan.visible;
            st.visibility_events.push(plan.visible);
        }
        st.renders
            .push(plan.items.iter().map(|i| i.trans.clone()).collect());
        st.render_rects.push(
            plan.items
                .iter()
                .map(|i| (i.pos_x, i.pos_y, i.actual_w, i.est_height))
                .collect(),
        );
        let masks: Vec<Rect> = plan
            .items
            .iter()
            .map(|i| {
                Rect::from_xywh(
                    i.pos_x - plan.scan_offset.0,
                    i.pos_y - plan.scan_offset.1,
                    i.actual_w.max(i.src_w + 16),
                    i.est_height.max((i.src_bottom_mon - i.src_top_mon) + 12),
                )
            })
            .collect();
        st.overlay_rects = masks.clone();
        Ok(masks)
    }
}

struct DimAwareOcr {
    state: Arc<Mutex<Scene>>,
}

impl OcrEngine for DimAwareOcr {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let (regions, ocr_mode) = {
            let st = self.state.lock().unwrap();
            (st.regions.clone(), st.ocr_mode)
        };
        let mut out = Vec::new();
        let mut partial_calls = 0usize;
        for reg in &regions {
            if !reg.visible {
                continue;
            }
            let masked = mask_rects.iter().any(|m| {
                let iw = m.right.min(reg.rect.right) - m.left.max(reg.rect.left);
                let ih = m.bottom.min(reg.rect.bottom) - m.top.max(reg.rect.top);
                iw > 0 && ih > 0 && (iw * ih) * 10 >= reg.rect.width() * reg.rect.height() * 3
            });
            if masked {
                continue;
            }
            let sample_x = (reg.rect.left + 8).clamp(0, frame.width as i32 - 1) as usize;
            let sample_y = (reg.rect.top + 10).clamp(0, frame.height as i32 - 1) as usize;
            let idx = (sample_y * frame.width as usize + sample_x) * 3;
            let px = [frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]];
            let diff = px[0].abs_diff(reg.fg[0]) as u32
                + px[1].abs_diff(reg.fg[1]) as u32
                + px[2].abs_diff(reg.fg[2]) as u32;
            if diff >= 30 {
                continue;
            }
            let effective_mode = if reg.follows_ocr_mode {
                ocr_mode
            } else {
                OcrMode::Full
            };
            match effective_mode {
                OcrMode::Full => out.push(OcrLine {
                    text: reg.text.clone(),
                    left: reg.rect.left,
                    top: reg.rect.top,
                    width: reg.rect.width(),
                    height: reg.rect.height(),
                    conf: 95.0,
                }),
                OcrMode::Empty => {}
                OcrMode::LeftPrefix => {
                    partial_calls += 1;
                    out.push(OcrLine {
                        text: "それでは".into(),
                        left: reg.rect.left,
                        top: reg.rect.top,
                        width: reg.rect.width() / 4,
                        height: reg.rect.height(),
                        conf: 70.0,
                    });
                }
            }
        }
        if partial_calls > 0 {
            self.state.lock().unwrap().partial_prefix_lines += partial_calls;
        }
        Ok(out)
    }
}

type Session = LiveSession<SceneCapture, DimAwareOcr, SceneOverlay>;

fn translate(text: &str) -> String {
    match text.trim() {
        "それでは、早く出発しましょう。" => "Shall we depart then?".into(),
        "それでは" => "Shall we?".into(),
        other => format!("TR:{other}"),
    }
}

fn spawn(state: Arc<Mutex<Scene>>, t0: Instant) -> Session {
    let worker = TranslationWorker::spawn_with_fn(|req| {
        Ok(TranslationOutput {
            translation: translate(&req.block.combined_text),
            speaker: None,
        })
    });
    LiveSession::with_worker(
        SceneCapture {
            state: Arc::clone(&state),
        },
        DimAwareOcr {
            state: Arc::clone(&state),
        },
        SceneOverlay {
            state: Arc::clone(&state),
        },
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
        t0,
    )
}

fn tick_until_full(session: &mut Session, state: &Arc<Mutex<Scene>>, t0: Instant) -> Instant {
    let mut now = t0;
    for _ in 0..60 {
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(30);
        let st = state.lock().unwrap();
        if st
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "Shall we depart then?"))
        {
            return now;
        }
    }
    panic!("initial full translation never rendered: {:?}", state.lock().unwrap().renders);
}

fn tick_for(
    session: &mut Session,
    now: &mut Instant,
    duration_ms: u64,
    step_ms: u64,
) {
    let end = *now + Duration::from_millis(duration_ms);
    while *now < end {
        *now += Duration::from_millis(step_ms);
        session.step_once(*now);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn dimmed_dialogue_box_keeps_full_translation_and_never_fragments_on_low_contrast_ocr() {
    let state = Arc::new(Mutex::new(Scene::persona3_dialogue()));
    let t0 = Instant::now();
    let mut session = spawn(Arc::clone(&state), t0);
    let mut now = tick_until_full(&mut session, &state, t0);
    now += Duration::from_secs(2);

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        // Choice menu opens and the game dims the dialogue box; low-contrast OCR drops it.
        st.dim_dialogue_box(0.55);
        st.ocr_mode = OcrMode::Empty;
    }
    tick_for(&mut session, &mut now, 1200, 60);

    {
        let st = state.lock().unwrap();
        let still_displayed = session
            .engine()
            .slots()
            .iter()
            .filter_map(|s| s.content.displayed())
            .any(|d| d.translation == "Shall we depart then?");
        assert!(
            still_displayed,
            "dimming must not evict the existing full-line translation; renders={:?} events={:?}",
            st.renders,
            st.visibility_events
        );
        assert!(
            st.renders
                .iter()
                .all(|r| r.iter().any(|t| t == "Shall we depart then?")),
            "full-line translation must never be dropped to an empty overlay; renders={:?}",
            st.renders
        );
    }

    // Delay past the peek cooldown, then trigger a fresh peek with another palette
    // shift while low-contrast OCR recovers only the leftmost prefix of the same line.
    now += Duration::from_secs(2);
    {
        let mut st = state.lock().unwrap();
        st.dim_dialogue_box(0.85);
        st.ocr_mode = OcrMode::LeftPrefix;
    }
    tick_for(&mut session, &mut now, 1500, 60);

    let st = state.lock().unwrap();
    assert!(
        st.partial_prefix_lines > 0,
        "left-prefix OCR must actually have been observed by the reconciler"
    );
    let still_displayed = session
        .engine()
        .slots()
        .iter()
        .filter_map(|s| s.content.displayed())
        .any(|d| d.translation == "Shall we depart then?");
    assert!(
        still_displayed,
        "left-prefix OCR must not replace the full translation with a tiny fragment; renders={:?}",
        st.renders
    );
    assert!(
        st.renders
            .iter()
            .all(|r| r.iter().any(|t| t == "Shall we depart then?")),
        "left-prefix OCR must not produce a fragment-only render; renders={:?}",
        st.renders
    );
    assert!(
        !st.renders
            .iter()
            .any(|r| r.iter().any(|t| t == "Shall we?")),
        "partial prefix translation must never render; renders={:?}",
        st.renders
    );
    let (x, y, w, h) = *st.render_rects.last().unwrap().first().unwrap();
    assert!(
        (x - 300).abs() <= 8 && (y - 230).abs() <= 8 && w > 300 && h >= 30,
        "full-line placement must remain intact; got {:?}",
        (x, y, w, h)
    );
    drop(st);
    session.shutdown();
}

fn engine_config() -> EngineConfig {
    EngineConfig {
        source_lang: "ja".to_string(),
        target_lang: "en".to_string(),
        occlusion_mode: OcclusionMode::Clip,
        absence_threshold: 2,
        choice_absence_threshold: 2,
        retry_backoff: Duration::from_millis(750),
        scan_offset: (0, 0),
        scan_w: 1166,
        scan_h: 422,
        mon_w: 1166,
        mon_h: 422,
    }
}

fn dialogue_block(text: &str, rect: Rect) -> DialogueBlock {
    DialogueBlock {
        lines: Vec::new(),
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        combined_text: text.to_string(),
        avg_line_height: rect.height(),
    }
}

fn observed(block: DialogueBlock, role: BlockRole) -> ObservedBlock {
    ObservedBlock {
        block,
        role,
        style: PresentationStyle {
            bg_patch: None,
            bg_rgba: Some([14, 15, 22, 238]),
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::InkPatch,
        },
        speaker: None,
    }
}

fn ocr_event(engine: &SceneEngine, blocks: Vec<ObservedBlock>) -> EngineEvent {
    EngineEvent::OcrObserved {
        epoch: engine.epoch(),
        blocks,
        viewport_w: 1166,
        viewport_h: 422,
    }
}

fn request_fences(effects: &[EngineEffect]) -> Vec<waytrans_core::scene::Fence> {
    effects
        .iter()
        .filter_map(|e| match e {
            EngineEffect::RequestTranslation(req) => Some(req.fence),
            _ => None,
        })
        .collect()
}

fn seed_displayed_dialogue(engine: &mut SceneEngine, now: Instant) {
    let full = dialogue_block(
        "それでは、早く出発しましょう。",
        Rect::from_xywh(300, 230, 520, 34),
    );
    let effects = engine.step(
        ocr_event(engine, vec![observed(full, BlockRole::Dialogue)]),
        now,
    );
    let fences = request_fences(&effects);
    assert_eq!(fences.len(), 1);
    engine.step(
        EngineEvent::TranslationCompleted {
            fence: fences[0],
            translation: "Shall we depart then?".to_string(),
            speaker: None,
        },
        now,
    );
}

#[test]
fn reconciler_treats_low_contrast_prefix_as_fragment_not_replacement() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    seed_displayed_dialogue(&mut engine, now);
    let prefix = dialogue_block(
        "それでは",
        Rect::from_xywh(300, 230, 130, 34),
    );
    let prefix_obs = observed(prefix, BlockRole::Dialogue);
    assert_eq!(
        classify_observation(&prefix_obs, engine.slots()),
        ObservationRelation::FragmentOf(engine.slots()[0].id)
    );
    let effects = engine.step(ocr_event(&engine, vec![prefix_obs]), now);
    assert!(request_fences(&effects).is_empty());
    assert_eq!(engine.slots().len(), 1);
    assert!(matches!(engine.slots()[0].content, SlotContent::Stable(_)));
    assert_eq!(
        engine.slots()[0]
            .content
            .displayed()
            .unwrap()
            .translation,
        "Shall we depart then?"
    );
}

#[test]
fn reconciler_preserves_full_line_and_refreshes_patch_on_partial_prefix_despite_source_change()
{
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    seed_displayed_dialogue(&mut engine, now);
    let full_rect = Rect::from_xywh(300, 230, 520, 34);
    let prefix = dialogue_block(
        "それでは",
        Rect::from_xywh(300, 230, 130, 34),
    );
    for scan in 0..4 {
        let effects = engine.step(
            ocr_event(
                &engine,
                vec![observed(prefix.clone(), BlockRole::Dialogue)],
            ),
            now,
        );
        assert!(
            request_fences(&effects).is_empty(),
            "scan {scan}: truncated prefix must never be queued for translation"
        );
        assert_eq!(engine.slots().len(), 1);
        assert!(matches!(engine.slots()[0].content, SlotContent::Stable(_)));
        let displayed = engine.slots()[0].content.displayed().unwrap();
        assert_eq!(displayed.translation, "Shall we depart then?");
        assert_eq!(displayed.source.rect, full_rect);
        assert_eq!(displayed.source.raw_text, "それでは、早く出発しましょう。");
    }
}

#[test]
fn reconciles_punctuation_and_space_omission_in_partial_prefix_as_fragment() {
    let src_rect = Rect::from_xywh(300, 230, 520, 34);
    let frag_rect = Rect::from_xywh(300, 230, 260, 34);
    for text in ["それでは早く", "それでは 早く", "それでは、早く"] {
        assert!(
            is_ocr_fragment_of_source(
                "それでは、早く出発しましょう。",
                text,
                frag_rect,
                src_rect,
            ),
            "fragment {text:?} with omitted punctuation/spacing must still match the full source line"
        );
    }
}

#[test]
fn luma_only_dimmed_sticky_is_not_scene_cut_evicted_by_disjoint_choice_ocr() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    seed_displayed_dialogue(&mut engine, now);
    let choice = dialogue_block("はい", Rect::from_xywh(480, 120, 160, 40));
    let effects = engine.step(
        ocr_event(
            &engine,
            vec![observed(choice, BlockRole::Choice)],
        ),
        now,
    );
    let fences = request_fences(&effects);
    assert_eq!(fences.len(), 1);
    engine.step(
        EngineEvent::TranslationCompleted {
            fence: fences[0],
            translation: "Yes".to_string(),
            speaker: None,
        },
        now,
    );
    for scan in 0..3 {
        let effects = engine.step(EngineEvent::Tick, now);
        assert!(request_fences(&effects).is_empty());
        assert!(
            engine.slots().iter().any(|slot| {
                slot.content
                    .displayed()
                    .is_some_and(|d| d.translation == "Shall we depart then?")
            }),
            "scan {scan}: dimmed dialogue must not be evicted by disjoint choice OCR"
        );
    }
    assert_eq!(engine.slots().len(), 2);
}

#[test]
fn dimmed_dialogue_box_stays_intact_while_choice_menu_is_ocr_visible() {
    let mut scene = Scene::persona3_dialogue();
    scene.regions.push(TextRegion {
        text: "はい".into(),
        rect: Rect::from_xywh(500, 120, 120, 40),
        bg: [42, 44, 96],
        fg: [236, 236, 242],
        visible: true,
        follows_ocr_mode: false,
    });
    let state = Arc::new(Mutex::new(scene));
    let t0 = Instant::now();
    let mut session = spawn(Arc::clone(&state), t0);
    let mut now = tick_until_full(&mut session, &state, t0);
    now += Duration::from_secs(2);

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.dim_dialogue_box(0.55);
        st.ocr_mode = OcrMode::Empty;
    }
    tick_for(&mut session, &mut now, 1500, 60);
    {
        let st = state.lock().unwrap();
        let still_displayed = session
            .engine()
            .slots()
            .iter()
            .filter_map(|s| s.content.displayed())
            .any(|d| d.translation == "Shall we depart then?");
        assert!(
            still_displayed,
            "dimming with a choice menu visible must keep the full dialogue translation; renders={:?}",
            st.renders
        );
        assert!(
            st.renders
                .iter()
                .all(|r| r.iter().any(|t| t == "Shall we depart then?")),
            "dialogue overlay must never be dropped while dimmed; renders={:?}",
            st.renders
        );
    }

    now += Duration::from_secs(2);
    {
        let mut st = state.lock().unwrap();
        st.dim_dialogue_box(0.85);
        st.ocr_mode = OcrMode::LeftPrefix;
    }
    tick_for(&mut session, &mut now, 1600, 60);
    let st = state.lock().unwrap();
    assert!(st.partial_prefix_lines > 0);
    let still_displayed = session
        .engine()
        .slots()
        .iter()
        .filter_map(|s| s.content.displayed())
        .any(|d| d.translation == "Shall we depart then?");
    assert!(
        still_displayed && st
            .renders
            .iter()
            .all(|r| r.iter().any(|t| t == "Shall we depart then?")),
        "choice menu + low-contrast prefix OCR must keep the full dialogue translation; renders={:?}",
        st.renders
    );
    assert!(
        !st.renders
            .iter()
            .any(|r| r.iter().any(|t| t == "Shall we?")),
        "partial prefix translation must never render; renders={:?}",
        st.renders
    );
    let last_rects = st.render_rects.last().cloned().unwrap_or_default();
    assert!(
        last_rects
            .iter()
            .any(|&(x, y, w, h)| (x - 300).abs() <= 8
                && (y - 230).abs() <= 8
                && w > 300
                && h >= 30),
        "full-line dialogue placement must remain intact; rects={:?}",
        last_rects
    );
    drop(st);
    session.shutdown();
}

#[test]
fn dimmed_two_line_dialogue_same_relation_never_shrinks_cover_rect_under_choice_group() {
    use waytrans_core::diff::sample_background_patch;

    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let full_rect = Rect::from_xywh(220, 260, 560, 84);
    let line1_rect = Rect::from_xywh(220, 260, 520, 38);

    let mut bright = Frame::new(1166, 422, vec![40u8; 1166 * 422 * 3]);
    for y in full_rect.top as u32..full_rect.bottom as u32 {
        for x in full_rect.left as u32..full_rect.right as u32 {
            let idx = ((y * 1166 + x) * 3) as usize;
            bright.rgb[idx..idx + 3].copy_from_slice(&[24, 34, 86]);
        }
    }
    let mut full_obs = observed(
        dialogue_block("…つか、もう出発する感じ？\nうん", full_rect),
        BlockRole::Dialogue,
    );
    full_obs.style.bg_patch = sample_background_patch(&bright, full_rect).map(Arc::new);

    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![full_obs]),
        Some(&bright),
        now,
    );
    let fences = request_fences(&effects);
    assert_eq!(fences.len(), 1);
    engine.step_with_frame(
        EngineEvent::TranslationCompleted {
            fence: fences[0],
            translation: "So we're heading out already? Yeah.".to_string(),
            speaker: None,
        },
        Some(&bright),
        now,
    );

    let dimmed = Frame::new(
        1166,
        422,
        bright
            .rgb
            .iter()
            .map(|&b| ((b as f32) * 0.55).round() as u8)
            .collect(),
    );
    let mut shrunk_obs = observed(
        dialogue_block("…つか、もう出発する感じ？", line1_rect),
        BlockRole::Dialogue,
    );
    shrunk_obs.style.bg_rgba = Some([13, 19, 47, 238]);
    shrunk_obs.style.bg_patch = sample_background_patch(&dimmed, line1_rect).map(Arc::new);
    let choice1 = observed(
        dialogue_block("一緒に行こう", Rect::from_xywh(680, 120, 220, 36)),
        BlockRole::Choice,
    );
    let choice2 = observed(
        dialogue_block("考えさせて", Rect::from_xywh(680, 170, 220, 36)),
        BlockRole::Choice,
    );

    assert_eq!(
        classify_observation(&shrunk_obs, engine.slots()),
        ObservationRelation::Same(engine.slots()[0].id)
    );
    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![shrunk_obs, choice1, choice2]),
        Some(&dimmed),
        now + Duration::from_millis(200),
    );
    let dialogue_slot = &engine.slots()[0];
    assert_eq!(
        dialogue_slot.rect, full_rect,
        "Same relation under dimmed choice menu must never shrink slot.rect"
    );
    let displayed = dialogue_slot.content.displayed().unwrap();
    assert_eq!(
        displayed.source.rect, full_rect,
        "displayed source rect must stay full 2-line rect so line 2 stays covered"
    );
    if let Some(patch) = displayed.style.bg_patch.as_ref() {
        assert!(
            patch.top + patch.height as i32 >= full_rect.bottom,
            "bg_patch bottom {} must still cover full 2-line bottom {}",
            patch.top + patch.height as i32,
            full_rect.bottom
        );
    }
    if let Some(plan) = effects.iter().find_map(|e| match e {
        EngineEffect::Present(p) => Some(p),
        _ => None,
    }) {
        let item = plan
            .items
            .iter()
            .find(|i| i.trans == "So we're heading out already? Yeah.")
            .expect("dialogue item present in plan");
        assert!(
            item.src_bottom_mon >= full_rect.bottom,
            "plan item src_bottom_mon {} shrunk below line 2 bottom {}",
            item.src_bottom_mon,
            full_rect.bottom
        );
    }
}

#[test]
fn dimmed_two_line_dialogue_line1_with_ocr_glitch_under_choices_never_replaces_or_shrinks() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let full_rect = Rect::from_xywh(220, 260, 560, 84);
    let line1_rect = Rect::from_xywh(220, 260, 520, 38);

    let full_obs = observed(
        dialogue_block("…つか、もう出発する感じ？\nんじゃ、オレの力が必要だな！", full_rect),
        BlockRole::Dialogue,
    );
    let effects = engine.step(ocr_event(&engine, vec![full_obs]), now);
    let fences = request_fences(&effects);
    assert_eq!(fences.len(), 1);
    engine.step(
        EngineEvent::TranslationCompleted {
            fence: fences[0],
            translation: "So we're heading out already? Then you'll need my power!".to_string(),
            speaker: None,
        },
        now,
    );

    let glitched_line1 = observed(
        dialogue_block("…つか、もう出発する感し？", line1_rect),
        BlockRole::Dialogue,
    );
    let choice1 = observed(
        dialogue_block("一緒に行こう", Rect::from_xywh(680, 120, 220, 36)),
        BlockRole::Choice,
    );
    let choice2 = observed(
        dialogue_block("考えさせて", Rect::from_xywh(680, 170, 220, 36)),
        BlockRole::Choice,
    );
    assert_eq!(
        classify_observation(&glitched_line1, engine.slots()),
        ObservationRelation::FragmentOf(engine.slots()[0].id),
        "dimmed line 1 with 1-char OCR glitch inside 2-line slot must classify as FragmentOf"
    );

    let effects = engine.step(
        ocr_event(&engine, vec![glitched_line1, choice1, choice2]),
        now + Duration::from_millis(200),
    );
    let dialogue_requests: Vec<_> = effects
        .iter()
        .filter(|e| matches!(e, EngineEffect::RequestTranslation(req) if req.role == BlockRole::Dialogue))
        .collect();
    assert!(
        dialogue_requests.is_empty(),
        "dimmed line-1 fragment must not trigger a replacement translation"
    );
    assert_eq!(engine.slots()[0].rect, full_rect);
    assert_eq!(
        engine.slots()[0].content.displayed().unwrap().translation,
        "So we're heading out already? Then you'll need my power!"
    );
}

#[test]
fn dimmed_two_line_fragment_over_animated_3d_bg_under_choices_never_promotes_or_shrinks() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let full_rect = Rect::from_xywh(220, 260, 560, 84);
    let line1_rect = Rect::from_xywh(220, 260, 520, 38);

    let frame1 = Frame::new(1166, 422, vec![48u8; 1166 * 422 * 3]);
    let full_obs = observed(
        dialogue_block("…つか、もう出発する感じ？\nんじゃ、オレの力が必要だな！", full_rect),
        BlockRole::Dialogue,
    );
    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![full_obs]),
        Some(&frame1),
        now,
    );
    let fences = request_fences(&effects);
    engine.step_with_frame(
        EngineEvent::TranslationCompleted {
            fence: fences[0],
            translation: "So we're heading out already? Then you'll need my power!".to_string(),
            speaker: None,
        },
        Some(&frame1),
        now,
    );

    let mut frame2 = Frame::new(1166, 422, vec![28u8; 1166 * 422 * 3]);
    for y in full_rect.top as u32..full_rect.bottom as u32 {
        for x in full_rect.left as u32..full_rect.right as u32 {
            let idx = ((y * 1166 + x) * 3) as usize;
            let wave = if (x / 12 + y / 12) % 2 == 0 { 18 } else { 95 };
            frame2.rgb[idx..idx + 3].copy_from_slice(&[wave, 26, 60]);
        }
    }
    let line1_obs = observed(
        dialogue_block("…つか、もう出発する感じ？", line1_rect),
        BlockRole::Dialogue,
    );
    let choice1 = observed(
        dialogue_block("一緒に行こう", Rect::from_xywh(680, 120, 220, 36)),
        BlockRole::Choice,
    );
    let choice2 = observed(
        dialogue_block("考えさせて", Rect::from_xywh(680, 170, 220, 36)),
        BlockRole::Choice,
    );

    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![line1_obs, choice1, choice2]),
        Some(&frame2),
        now + Duration::from_millis(200),
    );
    let dialogue_requests: Vec<_> = effects
        .iter()
        .filter(|e| matches!(e, EngineEffect::RequestTranslation(req) if req.role == BlockRole::Dialogue))
        .collect();
    assert!(
        dialogue_requests.is_empty(),
        "dimmed 2-line fragment under active choice menu must not promote to 1-line replacement on translucent 3D background motion"
    );
    assert_eq!(engine.slots()[0].rect, full_rect);
    assert_eq!(
        engine.slots()[0].content.displayed().unwrap().source.rect,
        full_rect
    );
}
