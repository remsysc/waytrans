use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
use waytrans_core::runtime::{
    LiveSession, LiveSessionConfig, TranslationOutput, TranslationWorker,
};
use waytrans_core::scene::{ObservedBlock, PresentationStyle, SlotContent};
use waytrans_core::text_pipe::TextPipeSession;
use waytrans_core::types::{
    CaptureEvent, CaptureTrust, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrEngine,
    OcrLine, OverlayPresenter, Rect, RenderPlan, Result, ScreenCapture, WaytransError,
};
use waytrans_core::vn_layout::BlockRole;

#[derive(Clone)]
struct ScriptState {
    width: u32,
    height: u32,
    frame: Frame,
    lines: Vec<OcrLine>,
    occluding: Vec<Rect>,
    events: Vec<CaptureEvent>,
    frame_seq: Option<u64>,
    scan_geom: Option<(i32, i32, u32, u32)>,
    capture_calls: usize,
    ocr_calls: usize,
    full_frame_ocr_calls: usize,
    capture_errors: u32,
    ocr_errors: u32,
    renders: Vec<Vec<String>>,
    render_bgs: Vec<Vec<Option<[u8; 4]>>>,
}

impl ScriptState {
    fn new(width: u32, height: u32, bg: [u8; 3]) -> Self {
        Self {
            width,
            height,
            frame: solid_frame(width, height, bg),
            lines: Vec::new(),
            occluding: Vec::new(),
            events: Vec::new(),
            frame_seq: None,
            scan_geom: None,
            capture_calls: 0,
            ocr_calls: 0,
            full_frame_ocr_calls: 0,
            capture_errors: 0,
            ocr_errors: 0,
            renders: Vec::new(),
            render_bgs: Vec::new(),
        }
    }
}

struct ScriptCapture {
    state: Arc<Mutex<ScriptState>>,
}

impl ScreenCapture for ScriptCapture {
    fn capture(&mut self) -> Result<Frame> {
        let mut st = self.state.lock().unwrap();
        if st.capture_errors > 0 {
            st.capture_errors -= 1;
            return Err(WaytransError::Capture("injected".into()));
        }
        st.capture_calls += 1;
        Ok(st.frame.clone())
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.state.lock().unwrap();
        st.scan_geom
            .unwrap_or((0, 0, st.width, st.height))
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        (0, 0, 1920, 1080)
    }

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }

    fn occluding_rects(&self) -> Vec<Rect> {
        self.state.lock().unwrap().occluding.clone()
    }

    fn drain_capture_events(&mut self) -> Vec<CaptureEvent> {
        std::mem::take(&mut self.state.lock().unwrap().events)
    }

    fn frame_sequence(&self) -> Option<u64> {
        self.state.lock().unwrap().frame_seq
    }
}

struct ScriptOcr {
    state: Arc<Mutex<ScriptState>>,
}

fn crop_matches(frame: &Frame, crop: &Frame, ox: u32, oy: u32) -> bool {
    let row_bytes = crop.width as usize * 3;
    for row in 0..crop.height as usize {
        let src = ((oy as usize + row) * frame.width as usize + ox as usize) * 3;
        let dst = row * row_bytes;
        if frame.rgb[src..src + row_bytes] != crop.rgb[dst..dst + row_bytes] {
            return false;
        }
    }
    true
}

fn find_crop_origin(frame: &Frame, crop: &Frame, lines: &[OcrLine]) -> Option<(u32, u32)> {
    let max_x = frame.width.checked_sub(crop.width)?;
    let max_y = frame.height.checked_sub(crop.height)?;
    let row_bytes = crop.width as usize * 3;
    if crop.rgb.len() < row_bytes {
        return None;
    }
    let first_row = &crop.rgb[..row_bytes];
    let mut fallback = None;
    for oy in 0..=max_y {
        for ox in 0..=max_x {
            let base = ((oy as usize) * frame.width as usize + ox as usize) * 3;
            if frame.rgb.len() < base + row_bytes {
                continue;
            }
            if &frame.rgb[base..base + row_bytes] != first_row {
                continue;
            }
            if !crop_matches(frame, crop, ox, oy) {
                continue;
            }
            let crop_rect = Rect::from_xywh(
                ox as i32,
                oy as i32,
                crop.width as i32,
                crop.height as i32,
            );
            let overlaps_line = lines.iter().any(|line| {
                line.left < crop_rect.right
                    && line.right() > crop_rect.left
                    && line.top < crop_rect.bottom
                    && line.bottom() > crop_rect.top
            });
            if overlaps_line {
                return Some((ox, oy));
            }
            if fallback.is_none() {
                fallback = Some((ox, oy));
            }
        }
    }
    fallback
}

impl OcrEngine for ScriptOcr {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let mut st = self.state.lock().unwrap();
        st.ocr_calls += 1;
        if st.ocr_errors > 0 {
            st.ocr_errors -= 1;
            return Err(WaytransError::Ocr("injected".into()));
        }
        if frame.width == st.frame.width && frame.height == st.frame.height {
            st.full_frame_ocr_calls += 1;
            let lines = st
                .lines
                .iter()
                .filter(|line| {
                    !mask_rects.iter().any(|m| {
                        line.left >= m.left
                            && line.top >= m.top
                            && line.right() <= m.right
                            && line.bottom() <= m.bottom
                    })
                })
                .cloned()
                .collect();
            return Ok(lines);
        }
        let Some((ox, oy)) = find_crop_origin(&st.frame, frame, &st.lines) else {
            return Ok(Vec::new());
        };
        let ox = ox as i32;
        let oy = oy as i32;
        let crop_right = ox + frame.width as i32;
        let crop_bottom = oy + frame.height as i32;
        let mut out = Vec::new();
        for line in &st.lines {
            if line.right() <= ox
                || line.left >= crop_right
                || line.bottom() <= oy
                || line.top >= crop_bottom
            {
                continue;
            }
            let left = (line.left - ox).max(0);
            let top = (line.top - oy).max(0);
            let right = (line.right() - ox).min(frame.width as i32);
            let bottom = (line.bottom() - oy).min(frame.height as i32);
            if right <= left || bottom <= top {
                continue;
            }
            if mask_rects.iter().any(|m| {
                left >= m.left && top >= m.top && right <= m.right && bottom <= m.bottom
            }) {
                continue;
            }
            out.push(OcrLine {
                text: line.text.clone(),
                left,
                top,
                width: right - left,
                height: bottom - top,
                conf: line.conf,
            });
        }
        Ok(out)
    }
}

struct ScriptOverlay {
    state: Arc<Mutex<ScriptState>>,
}

impl OverlayPresenter for ScriptOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        st.renders
            .push(plan.items.iter().map(|item| item.trans.clone()).collect());
        st.render_bgs
            .push(plan.items.iter().map(|item| item.bg_rgba).collect());
        Ok(Vec::new())
    }
}

fn solid_frame(width: u32, height: u32, rgb: [u8; 3]) -> Frame {
    let mut buf = Vec::with_capacity((width * height * 3) as usize);
    for _ in 0..(width * height) {
        buf.extend_from_slice(&rgb);
    }
    Frame::new(width, height, buf)
}

fn fill_rect(frame: &mut Frame, rect: Rect, color: [u8; 3]) {
    let w = frame.width as i32;
    let h = frame.height as i32;
    let x0 = rect.left.clamp(0, w) as usize;
    let x1 = rect.right.clamp(0, w) as usize;
    let y0 = rect.top.clamp(0, h) as usize;
    let y1 = rect.bottom.clamp(0, h) as usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (y * frame.width as usize + x) * 3;
            frame.rgb[idx..idx + 3].copy_from_slice(&color);
        }
    }
}

fn draw_box(frame: &mut Frame, rect: Rect, bg: [u8; 3], fg: [u8; 3]) {
    fill_rect(frame, rect, bg);
    let mut x = rect.left + 4;
    while x + 5 < rect.right {
        fill_rect(
            frame,
            Rect::from_xywh(x, rect.top + 4, 4, (rect.height() - 8).max(2)),
            fg,
        );
        x += 9;
    }
}

fn map_frame(frame: &Frame, map: impl Fn([u8; 3]) -> [u8; 3]) -> Frame {
    let mut rgb = Vec::with_capacity(frame.rgb.len());
    for chunk in frame.rgb.chunks_exact(3) {
        let out = map([chunk[0], chunk[1], chunk[2]]);
        rgb.extend_from_slice(&out);
    }
    Frame::new(frame.width, frame.height, rgb)
}

fn block(text: &str, rect: Rect) -> DialogueBlock {
    DialogueBlock {
        lines: vec![OcrLine {
            text: text.to_string(),
            left: rect.left,
            top: rect.top,
            width: rect.width(),
            height: rect.height(),
            conf: 95.0,
        }],
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
        combined_text: text.to_string(),
        avg_line_height: rect.height(),
    }
}

fn style_with(tag: u8) -> PresentationStyle {
    PresentationStyle {
        bg_patch: None,
        bg_rgba: Some([tag, tag, tag, 238]),
        bg_gradient: None,
        text_style: None,
        mask_mode: MaskMode::InkPatch,
    }
}

fn observed(text: &str, rect: Rect, role: BlockRole) -> ObservedBlock {
    ObservedBlock {
        block: block(text, rect),
        role,
        style: style_with(10),
        speaker: None,
    }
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
        scan_w: 800,
        scan_h: 600,
        mon_w: 1920,
        mon_h: 1080,
    }
}

fn ocr_event(engine: &SceneEngine, blocks: Vec<ObservedBlock>) -> EngineEvent {
    EngineEvent::OcrObserved {
        epoch: engine.epoch(),
        blocks,
        viewport_w: 800,
        viewport_h: 600,
    }
}

fn first_request(effects: &[EngineEffect]) -> waytrans_core::scene::Fence {
    effects
        .iter()
        .find_map(|effect| match effect {
            EngineEffect::RequestTranslation(req) => Some(req.fence),
            _ => None,
        })
        .expect("expected translation request")
}

fn complete(engine: &mut SceneEngine, fence: waytrans_core::scene::Fence, text: &str, now: Instant) {
    engine.step(
        EngineEvent::TranslationCompleted {
            fence,
            translation: text.to_string(),
            speaker: None,
        },
        now,
    );
}

fn spawn_script(
    state: &Arc<Mutex<ScriptState>>,
    worker: TranslationWorker,
    config: LiveSessionConfig,
    t0: Instant,
) -> LiveSession<ScriptCapture, ScriptOcr, ScriptOverlay> {
    LiveSession::with_worker(
        ScriptCapture {
            state: Arc::clone(state),
        },
        ScriptOcr {
            state: Arc::clone(state),
        },
        ScriptOverlay {
            state: Arc::clone(state),
        },
        worker,
        None,
        config,
        t0,
    )
}

fn line(text: &str, rect: Rect) -> OcrLine {
    OcrLine {
        text: text.to_string(),
        left: rect.left,
        top: rect.top,
        width: rect.width(),
        height: rect.height(),
        conf: 95.0,
    }
}

fn immediate_worker() -> TranslationWorker {
    TranslationWorker::spawn_with_fn(|req| {
        Ok(TranslationOutput {
            translation: format!("EN:{}", req.block.combined_text.trim()),
            speaker: None,
        })
    })
}

#[test]
fn grown_sentence_with_high_similarity_extends_instead_of_same() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 400, 300, 60);
    let old = "これはとても長い台詞";
    let effects = engine.step(
        ocr_event(&engine, vec![observed(old, rect, BlockRole::Dialogue)]),
        now,
    );
    let fence = first_request(&effects);
    complete(&mut engine, fence, "This is a long line", now);

    let grown = "これはとても長い台詞ですよ";
    let effects = engine.step(
        ocr_event(&engine, vec![observed(grown, rect, BlockRole::Dialogue)]),
        now,
    );
    let requests: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::RequestTranslation(req) => Some(req),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].block.combined_text, grown);
}

#[test]
fn same_observation_cancels_replacing_incoming_when_original_displayed_returns() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 400, 300, 60);
    let original = "元の台詞です";
    let glitch = "ゴミの台詞です";
    let effects = engine.step(
        ocr_event(
            &engine,
            vec![observed(original, rect, BlockRole::Dialogue)],
        ),
        now,
    );
    let fence_a = first_request(&effects);
    complete(&mut engine, fence_a, "Original", now);

    let effects = engine.step(
        ocr_event(&engine, vec![observed(glitch, rect, BlockRole::Dialogue)]),
        now,
    );
    let fence_b = first_request(&effects);
    let effects = engine.step(
        ocr_event(
            &engine,
            vec![observed(original, rect, BlockRole::Dialogue)],
        ),
        now,
    );
    let cancels: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::CancelTranslation(fence) => Some(*fence),
            _ => None,
        })
        .collect();
    assert_eq!(cancels, vec![fence_b]);
    assert!(engine.slots()[0].content.pending().is_none());
    assert_eq!(
        engine.slots()[0]
            .content
            .displayed()
            .unwrap()
            .translation,
        "Original"
    );

    let effects = engine.step(
        EngineEvent::TranslationCompleted {
            fence: fence_b,
            translation: "Garbage".to_string(),
            speaker: None,
        },
        now,
    );
    assert!(effects.is_empty());
    assert_eq!(
        engine.slots()[0]
            .content
            .displayed()
            .unwrap()
            .translation,
        "Original"
    );
}

#[test]
fn static_scene_cut_absence_followup_evicts_stale_slot() {
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [20, 24, 36])));
    let rect = Rect::from_xywh(100, 400, 360, 48);
    state.lock().unwrap().lines = vec![line("古いシーンの台詞", rect)];
    let t0 = Instant::now();
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let mut now = t0;
    session.step_once(now);
    for _ in 0..30 {
        now += Duration::from_millis(10);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(1));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:古いシーンの台詞"))
        {
            break;
        }
    }
    assert!(!session.engine().slots().is_empty());

    {
        let mut st = state.lock().unwrap();
        st.lines.clear();
        st.frame = solid_frame(800, 600, [80, 60, 40]);
    }
    now += Duration::from_millis(150);
    session.step_once(now);
    assert_eq!(session.engine().slots().len(), 1);
    for _ in 0..4 {
        now += Duration::from_millis(150);
        session.step_once(now);
    }
    assert!(
        session.engine().slots().is_empty(),
        "static scene-cut frames must follow up absence confirmation and evict stale slots"
    );
    session.shutdown();
}

#[test]
fn has_pending_absence_confirmation_tracks_unseen_slots() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 400, 300, 60);
    let effects = engine.step(
        ocr_event(&engine, vec![observed("台詞です", rect, BlockRole::Dialogue)]),
        now,
    );
    let fence = first_request(&effects);
    complete(&mut engine, fence, "Line", now);
    assert!(!engine.has_pending_absence_confirmation());
    engine.step(ocr_event(&engine, vec![]), now);
    assert_eq!(engine.slots()[0].absent_streak, 1);
    assert!(engine.has_pending_absence_confirmation());
    engine.step(ocr_event(&engine, vec![]), now);
    assert!(engine.slots().is_empty());
    assert!(!engine.has_pending_absence_confirmation());
}

#[test]
fn dimmed_or_inverted_frame_patch_protects_slot_from_eviction() {
    for transform in [
        (|v: [u8; 3]| {
            [
                (v[0] as f32 * 0.55).round() as u8,
                (v[1] as f32 * 0.55).round() as u8,
                (v[2] as f32 * 0.55).round() as u8,
            ]
        }) as fn([u8; 3]) -> [u8; 3],
        (|v: [u8; 3]| [255 - v[0], 255 - v[1], 255 - v[2]]) as fn([u8; 3]) -> [u8; 3],
    ] {
        let now = Instant::now();
        let mut engine = SceneEngine::new(engine_config());
        let rect = Rect::from_xywh(110, 210, 400, 44);
        let mut frame = solid_frame(800, 600, [70, 92, 96]);
        draw_box(&mut frame, rect, [52, 54, 130], [232, 232, 240]);
        let obs = observed(
            "それでは、早く出発しましょう。",
            rect,
            BlockRole::Dialogue,
        );
        let effects = engine.step_with_frame(
            ocr_event(&engine, vec![obs]),
            Some(&frame),
            now,
        );
        let fence = first_request(&effects);
        complete(&mut engine, fence, "Shall we depart then?", now);
        let transformed = map_frame(&frame, transform);
        for _ in 0..4 {
            engine.step_with_frame(
                EngineEvent::OcrObserved {
                    epoch: engine.epoch(),
                    blocks: Vec::new(),
                    viewport_w: 800,
                    viewport_h: 600,
                },
                Some(&transformed),
                now,
            );
        }
        assert_eq!(engine.slots().len(), 1);
        assert_eq!(engine.slots()[0].absent_streak, 0);
        assert_eq!(
            engine.slots()[0]
                .content
                .displayed()
                .unwrap()
                .translation,
            "Shall we depart then?"
        );
    }
}

#[test]
fn stale_completion_rejected_when_source_vanished_behind_replacing_line() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 200, 400, 50);
    let mut frame_a = solid_frame(800, 600, [70, 92, 96]);
    draw_box(&mut frame_a, rect, [52, 54, 130], [232, 232, 240]);
    let obs_a = observed("古い台詞です", rect, BlockRole::Dialogue);
    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![obs_a]),
        Some(&frame_a),
        now,
    );
    let fence_a = first_request(&effects);
    complete(&mut engine, fence_a, "Old line", now);

    let mut frame_b = solid_frame(800, 600, [70, 92, 96]);
    draw_box(&mut frame_b, rect, [90, 40, 40], [40, 240, 60]);
    let obs_b = observed("新しい台詞です", rect, BlockRole::Dialogue);
    let effects = engine.step_with_frame(
        ocr_event(&engine, vec![obs_b]),
        Some(&frame_b),
        now,
    );
    let fence_b = first_request(&effects);
    let frame_gone = solid_frame(800, 600, [70, 92, 96]);
    engine.step_with_frame(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: Vec::new(),
            viewport_w: 800,
            viewport_h: 600,
        },
        Some(&frame_gone),
        now,
    );
    let effects = engine.step(
        EngineEvent::TranslationCompleted {
            fence: fence_b,
            translation: "Stale new line".to_string(),
            speaker: None,
        },
        now,
    );
    assert!(effects
        .iter()
        .all(|effect| !matches!(effect, EngineEffect::Present(_))));
    let slot = &engine.slots()[0];
    assert!(matches!(slot.content, SlotContent::Stable(_)));
    assert_eq!(slot.content.displayed().unwrap().translation, "Old line");
    assert!(slot.content.pending().is_none());
}

#[test]
fn changed_visual_patch_promotes_shorter_substring_line_to_replace() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let long_text = "本当にありがとうございます、助かりました";
    let short_text = "ありがとうございます";
    let long_rect = Rect::from_xywh(100, 200, 450, 40);
    let short_rect = Rect::from_xywh(100, 200, 160, 40);
    let mut frame_long = solid_frame(800, 600, [70, 92, 96]);
    draw_box(&mut frame_long, long_rect, [52, 54, 130], [232, 232, 240]);
    let effects = engine.step_with_frame(
        ocr_event(
            &engine,
            vec![observed(long_text, long_rect, BlockRole::Dialogue)],
        ),
        Some(&frame_long),
        now,
    );
    let fence = first_request(&effects);
    complete(&mut engine, fence, "Thank you very much", now);

    let mut frame_short = solid_frame(800, 600, [70, 92, 96]);
    draw_box(&mut frame_short, short_rect, [52, 54, 130], [232, 232, 240]);
    let effects = engine.step_with_frame(
        ocr_event(
            &engine,
            vec![observed(short_text, short_rect, BlockRole::Dialogue)],
        ),
        Some(&frame_short),
        now,
    );
    let requests: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::RequestTranslation(req) => Some(req),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].block.combined_text, short_text);
}

#[test]
fn settle_gate_waits_for_quiet_frames_and_reports_settling_idle() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [10, 10, 10])));
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    assert!(session.is_idle());

    state.lock().unwrap().frame = solid_frame(800, 600, [120, 120, 120]);
    let delay = session.step_once(t0 + Duration::from_millis(16));
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    assert!(!session.is_idle());
    assert!(delay <= Duration::from_millis(16));

    session.step_once(t0 + Duration::from_millis(32));
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    session.step_once(t0 + Duration::from_millis(48));
    assert_eq!(state.lock().unwrap().ocr_calls, 2);
    session.shutdown();
}

#[test]
fn style_only_luma_redraw_bypasses_settle_and_refreshes_on_tick_one() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [70, 92, 96])));
    let rect = Rect::from_xywh(110, 210, 400, 44);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, rect, [52, 54, 130], [232, 232, 240]);
        st.lines = vec![line("それでは、早く出発しましょう。", rect)];
    }
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let mut now = t0;
    for _ in 0..40 {
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        now += Duration::from_millis(16);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:それでは、早く出発しましょう。"))
        {
            break;
        }
    }
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.ocr_calls = 0;
        let dimmed = map_frame(&st.frame, |v| {
            [
                (v[0] as f32 * 0.7).round() as u8,
                (v[1] as f32 * 0.7).round() as u8,
                (v[2] as f32 * 0.7).round() as u8,
            ]
        });
        st.frame = dimmed;
    }
    session.step_once(now + Duration::from_millis(16));
    let st = state.lock().unwrap();
    assert_eq!(st.ocr_calls, 1);
    assert!(st
        .renders
        .last()
        .is_some_and(|r| r.iter().any(|t| t == "EN:それでは、早く出発しましょう。")));
    drop(st);
    session.shutdown();
}

#[test]
fn live_session_coalesces_translation_requests_into_one_batch() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    {
        let mut st = state.lock().unwrap();
        st.lines = vec![
            line("一つ目の台詞", Rect::from_xywh(100, 200, 240, 44)),
            line("二つ目の台詞", Rect::from_xywh(100, 320, 240, 44)),
        ];
    }
    let batches = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let batches_worker = Arc::clone(&batches);
    let worker = TranslationWorker::spawn_batch_with_fn(move |batch| {
        batches_worker.lock().unwrap().push(
            batch
                .targets
                .iter()
                .map(|target| target.block.combined_text.clone())
                .collect(),
        );
        Ok(batch
            .targets
            .iter()
            .map(|target| TranslationOutput {
                translation: format!("EN:{}", target.block.combined_text.trim()),
                speaker: None,
            })
            .collect())
    });
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, worker, config, t0);
    let mut now = t0;
    session.step_once(now);
    for _ in 0..40 {
        now += Duration::from_millis(10);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.len() == 2)
        {
            break;
        }
    }
    let recorded = batches.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "expected one batch, got {recorded:?}");
    assert_eq!(recorded[0].len(), 2);
    let rendered = state.lock().unwrap().renders.last().cloned().unwrap();
    assert!(rendered.contains(&"EN:一つ目の台詞".to_string()));
    assert!(rendered.contains(&"EN:二つ目の台詞".to_string()));
    session.shutdown();
}

#[test]
fn text_pipe_submits_all_blocks_for_a_turn_in_one_batch() {
    let batches = Arc::new(Mutex::new(Vec::<usize>::new()));
    let batches_worker = Arc::clone(&batches);
    let worker = TranslationWorker::spawn_batch_with_fn(move |batch| {
        batches_worker.lock().unwrap().push(batch.targets.len());
        Ok(batch
            .targets
            .iter()
            .map(|target| TranslationOutput {
                translation: format!("EN:{}", target.block.combined_text.trim()),
                speaker: None,
            })
            .collect())
    });
    let renders = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    struct PipeOverlay {
        renders: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl OverlayPresenter for PipeOverlay {
        fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
            self.renders
                .lock()
                .unwrap()
                .push(plan.items.iter().map(|item| item.trans.clone()).collect());
            Ok(Vec::new())
        }
    }
    let mut session = TextPipeSession::with_worker(
        PipeOverlay {
            renders: Arc::clone(&renders),
        },
        worker,
        None,
        "ja",
        "en",
        1920,
        1080,
        None,
    );
    assert!(session.ingest_raw("花村陽介「明日は日曜だし、集合な」"));
    let mut rendered = false;
    for _ in 0..60 {
        if session.poll_render() {
            rendered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rendered, "text pipe session must render");
    assert_eq!(*batches.lock().unwrap(), vec![2]);
    assert_eq!(renders.lock().unwrap().len(), 1);
    session.shutdown();
}

#[test]
fn engine_capture_lost_bumps_epoch_clears_slots_and_cancels() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 400, 300, 60);
    let effects = engine.step(
        ocr_event(&engine, vec![observed("台詞です", rect, BlockRole::Dialogue)]),
        now,
    );
    let fence = first_request(&effects);
    complete(&mut engine, fence, "Line", now);
    let old_epoch = engine.epoch();
    let effects = engine.step(EngineEvent::CaptureLost, now);
    assert_eq!(engine.epoch().0, old_epoch.0 + 1);
    assert!(engine.slots().is_empty());
    let cancels: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::CancelEpoch(epoch) => Some(*epoch),
            _ => None,
        })
        .collect();
    assert_eq!(cancels, vec![old_epoch]);
    let plan = effects
        .iter()
        .find_map(|effect| match effect {
            EngineEffect::Present(plan) => Some(plan),
            _ => None,
        })
        .expect("capture loss must emit present plan");
    assert_eq!(plan.epoch, engine.epoch().0);
    assert!(plan.items.is_empty());
}

#[test]
fn runtime_capture_lost_skips_capture_and_clears_epoch() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    {
        let mut st = state.lock().unwrap();
        st.lines = vec![line("台詞です", Rect::from_xywh(100, 400, 240, 44))];
    }
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().capture_calls, 1);
    assert_eq!(session.engine().slots().len(), 1);

    state
        .lock()
        .unwrap()
        .events
        .push(CaptureEvent::Lost("backend gone".into()));
    let delay = session.step_once(t0 + Duration::from_millis(10));
    {
        let st = state.lock().unwrap();
        assert_eq!(st.capture_calls, 1);
    }
    assert!(session.is_capture_lost());
    assert!(session.engine().slots().is_empty());
    assert_eq!(delay, Duration::from_millis(250));

    session.step_once(t0 + Duration::from_millis(260));
    assert!(!session.is_capture_lost());
    assert_eq!(state.lock().unwrap().capture_calls, 2);
    session.shutdown();
}

#[test]
fn runtime_resized_capture_event_resets_scan_state() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    state
        .lock()
        .unwrap()
        .events
        .push(CaptureEvent::Resized {
            width: 800,
            height: 600,
        });
    session.step_once(t0 + Duration::from_millis(10));
    assert_eq!(state.lock().unwrap().ocr_calls, 2);
    session.shutdown();
}

#[test]
fn capture_errors_back_off_exponentially_and_reset_on_success() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    state.lock().unwrap().capture_errors = 2;
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(20));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let first = session.step_once(t0);
    let second = session.step_once(t0 + Duration::from_millis(10));
    let third = session.step_once(t0 + Duration::from_millis(20));
    assert!(first >= Duration::from_millis(50));
    assert!(second > first);
    assert!(second <= Duration::from_millis(500));
    assert!(third <= Duration::from_millis(50));
    state.lock().unwrap().capture_errors = 1;
    let again = session.step_once(t0 + Duration::from_millis(30));
    assert_eq!(again, first);
    session.shutdown();
}

#[test]
fn same_observation_deadbands_ignore_tiny_geometry_and_style_jitter() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(100, 400, 300, 60);
    let effects = engine.step(
        ocr_event(&engine, vec![observed("同じ台詞です", rect, BlockRole::Dialogue)]),
        now,
    );
    let fence = first_request(&effects);
    complete(&mut engine, fence, "Same line", now);

    let jitter_rect = rect.translated(2, 1);
    let mut jitter = observed("同じ台詞です", jitter_rect, BlockRole::Dialogue);
    jitter.block.left += 2;
    jitter.block.right -= 1;
    jitter.block.top += 1;
    jitter.block.bottom += 1;
    jitter.style.bg_rgba = Some([13, 11, 12, 240]);
    let effects = engine.step(ocr_event(&engine, vec![jitter]), now);
    assert!(effects
        .iter()
        .all(|effect| !matches!(effect, EngineEffect::Present(_))));
    assert_eq!(engine.slots()[0].rect, rect);

    let mut shifted = observed("同じ台詞です", rect, BlockRole::Dialogue);
    shifted.style.bg_rgba = Some([200, 200, 200, 238]);
    let effects = engine.step(ocr_event(&engine, vec![shifted]), now);
    let plans: Vec<_> = effects
        .iter()
        .filter_map(|effect| match effect {
            EngineEffect::Present(plan) => Some(plan),
            _ => None,
        })
        .collect();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].items[0].bg_rgba, Some([200, 200, 200, 238]));
}

#[test]
fn occluding_rects_are_masked_in_image_signature() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    state.lock().unwrap().occluding = vec![Rect::from_xywh(0, 0, 160, 160)];
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().ocr_calls, 1);

    {
        let mut st = state.lock().unwrap();
        fill_rect(&mut st.frame, Rect::from_xywh(0, 0, 100, 100), [240, 240, 240]);
    }
    session.step_once(t0 + Duration::from_millis(200));
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    session.shutdown();
}

#[test]
fn ocr_error_retries_on_next_tick_without_advancing_signature() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    state.lock().unwrap().ocr_errors = 1;
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    session.step_once(t0 + Duration::from_millis(10));
    assert_eq!(state.lock().unwrap().ocr_calls, 2);
    session.shutdown();
}

#[test]
fn manual_scan_and_resume_reset_scan_state_without_pausing() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    session.step_once(t0);
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    session.step_once(t0 + Duration::from_millis(10));
    assert_eq!(state.lock().unwrap().ocr_calls, 1);
    session.trigger_manual_scan();
    assert!(!session.is_paused());
    session.step_once(t0 + Duration::from_millis(20));
    assert_eq!(state.lock().unwrap().ocr_calls, 2);
    session.set_paused(true);
    session.set_paused(false);
    session.step_once(t0 + Duration::from_millis(21));
    assert_eq!(state.lock().unwrap().ocr_calls, 3);
    session.shutdown();
}

#[test]
fn live_session_is_not_idle_while_retrying_failed_slot() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    state.lock().unwrap().lines = vec![line("台詞です", Rect::from_xywh(100, 400, 240, 44))];
    let worker = TranslationWorker::spawn_with_fn(|_req| Err("injected".to_string()));
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = spawn_script(&state, worker, config, t0);
    session.step_once(t0);
    let mut now = t0;
    for _ in 0..100 {
        now += Duration::from_millis(5);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        if session
            .engine()
            .slots()
            .iter()
            .any(|slot| matches!(slot.content, SlotContent::Failed { .. }))
        {
            break;
        }
    }
    assert!(session
        .engine()
        .slots()
        .iter()
        .any(|slot| matches!(slot.content, SlotContent::Failed { .. })));
    assert!(!session.is_idle());
    session.shutdown();
}

#[test]
fn pending_translation_wait_does_not_recapture_static_frames_at_8ms() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let rect = Rect::from_xywh(120, 440, 460, 48);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, rect, [24, 30, 68], [240, 240, 248]);
        st.lines = vec![line("テスト台詞です。", rect)];
        st.frame_seq = Some(1);
    }
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
        Ok(TranslationOutput {
            translation: format!("EN:{}", req.block.combined_text),
            speaker: None,
        })
    });
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, worker, config, t0);
    let mut now = t0;
    let first_delay = session.step_once(now);
    assert!(first_delay <= Duration::from_millis(8));
    assert_eq!(state.lock().unwrap().capture_calls, 1);

    let end = t0 + Duration::from_millis(300);
    let mut steps = 0usize;
    while now < end {
        now += first_delay;
        {
            let mut st = state.lock().unwrap();
            st.frame_seq = st.frame_seq.map(|s| s + 1);
        }
        let d = session.step_once(now);
        assert!(d <= Duration::from_millis(8));
        steps += 1;
    }
    let capture_calls = state.lock().unwrap().capture_calls;
    let _ = release_tx.send(());
    assert!(
        steps >= 30,
        "expected fast 8ms drain ticks while pending; got {steps}"
    );
    assert!(
        capture_calls <= 4,
        "pending translation wait must not spin capture at 125 Hz; got {capture_calls} captures in 300ms"
    );
    session.shutdown();
}

#[test]
fn animated_3d_background_outside_static_dialogue_does_not_spin_16ms_or_full_ocr() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let dialogue_rect = Rect::from_xywh(120, 440, 520, 64);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, dialogue_rect, [20, 28, 64], [240, 240, 248]);
        st.lines = vec![line("もう出発する感じか？", dialogue_rect)];
        st.frame_seq = Some(1);
    }
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let mut now = t0;
    for _ in 0..40 {
        let d = session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        now += d.max(Duration::from_millis(8));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:もう出発する感じか？"))
        {
            break;
        }
    }
    assert!(state
        .lock()
        .unwrap()
        .renders
        .last()
        .is_some_and(|r| r.iter().any(|t| t == "EN:もう出発する感じか？")));

    {
        let mut st = state.lock().unwrap();
        st.capture_calls = 0;
        st.ocr_calls = 0;
    }

    let sim_start = now;
    let sim_end = sim_start + Duration::from_millis(1000);
    let mut tick = 0u8;
    let mut sub_base_delays = 0usize;
    while now < sim_end {
        tick = tick.wrapping_add(1);
        {
            let mut st = state.lock().unwrap();
            let v = if tick % 2 == 0 { 40 } else { 190 };
            fill_rect(&mut st.frame, Rect::from_xywh(20, 20, 480, 240), [v, 80, 255 - v]);
            st.frame_seq = st.frame_seq.map(|s| s + 1);
        }
        let d = session.step_once(now);
        if d < Duration::from_millis(150) {
            sub_base_delays += 1;
        }
        now += d;
    }

    let (capture_calls, ocr_calls) = {
        let st = state.lock().unwrap();
        (st.capture_calls, st.ocr_calls)
    };
    assert_eq!(
        sub_base_delays, 0,
        "background-only 3D animation must not drop polling delay below base_interval (150ms)"
    );
    assert!(
        capture_calls <= 8,
        "background-only 3D animation must stay near base_interval cadence; got {capture_calls} captures in 1s"
    );
    assert!(
        ocr_calls <= 2,
        "background-only 3D animation must suppress repeated full-frame OCR; got {ocr_calls} OCR calls in 1s"
    );

    let choice_rect = Rect::from_xywh(160, 120, 260, 44);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, choice_rect, [240, 240, 245], [20, 20, 24]);
        st.lines.push(line("一緒に行こう", choice_rect));
        st.frame_seq = st.frame_seq.map(|s| s + 1);
    }
    now += Duration::from_millis(150);
    session.step_once(now);
    for _ in 0..20 {
        now += Duration::from_millis(150);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう"))
        {
            break;
        }
    }
    assert!(
        state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう")),
        "new UI appearing outside static dialogue ROI must still be detected and translated"
    );
    session.shutdown();
}

#[test]
fn flanking_3d_background_animation_around_static_dialogue_does_not_trigger_full_ocr() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let dialogue_rect = Rect::from_xywh(220, 440, 360, 56);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, dialogue_rect, [20, 28, 64], [240, 240, 248]);
        st.lines = vec![line("もう出発する感じか？", dialogue_rect)];
        st.frame_seq = Some(1);
    }
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let mut now = t0;
    for _ in 0..40 {
        let d = session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        now += d.max(Duration::from_millis(8));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:もう出発する感じか？"))
        {
            break;
        }
    }
    assert!(state
        .lock()
        .unwrap()
        .renders
        .last()
        .is_some_and(|r| r.iter().any(|t| t == "EN:もう出発する感じか？")));
    {
        let mut st = state.lock().unwrap();
        st.capture_calls = 0;
        st.ocr_calls = 0;
        st.full_frame_ocr_calls = 0;
    }

    let left_flank = Rect::from_xywh(20, 420, 120, 90);
    let right_flank = Rect::from_xywh(660, 420, 120, 90);
    let sim_start = now;
    let sim_end = sim_start + Duration::from_millis(2000);
    let mut tick = 0u8;
    let mut sub_base_delays = 0usize;
    while now < sim_end {
        tick = tick.wrapping_add(1);
        {
            let mut st = state.lock().unwrap();
            let v = if tick % 2 == 0 { 40 } else { 190 };
            let color = [v, 80, 255 - v];
            fill_rect(&mut st.frame, left_flank, color);
            fill_rect(&mut st.frame, right_flank, color);
            st.frame_seq = st.frame_seq.map(|s| s + 1);
        }
        let d = session.step_once(now);
        if d < Duration::from_millis(150) {
            sub_base_delays += 1;
        }
        now += d;
    }

    let (capture_calls, ocr_calls, full_frame_ocr_calls) = {
        let st = state.lock().unwrap();
        (st.capture_calls, st.ocr_calls, st.full_frame_ocr_calls)
    };
    assert_eq!(
        sub_base_delays, 0,
        "flanking background animation must not drop polling delay below base_interval (150ms)"
    );
    assert!(
        capture_calls <= 16,
        "flanking background animation must stay near base_interval cadence; got {capture_calls} captures in 2s"
    );
    assert_eq!(
        full_frame_ocr_calls, 0,
        "flanking animation dirty rect spanning static dialogue must not trigger full-frame OCR"
    );
    assert!(
        ocr_calls <= 4,
        "flanking animation must not trigger repeated probes or full OCR; got {ocr_calls} OCR calls in 2s"
    );

    let choice_rect = Rect::from_xywh(660, 430, 110, 40);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, choice_rect, [240, 240, 245], [20, 20, 24]);
        st.lines.push(line("一緒に行こう", choice_rect));
        st.frame_seq = st.frame_seq.map(|s| s + 1);
    }
    now += Duration::from_millis(150);
    session.step_once(now);
    for _ in 0..20 {
        now += Duration::from_millis(150);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう"))
        {
            break;
        }
    }
    assert!(
        state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう")),
        "new text in flanking region must still be detected and translated"
    );
    session.shutdown();
}

#[test]
fn pending_outside_dirty_probes_even_when_frame_sequence_stops_advancing() {
    let t0 = Instant::now();
    let state = Arc::new(Mutex::new(ScriptState::new(800, 600, [30, 30, 40])));
    let dialogue_rect = Rect::from_xywh(120, 440, 520, 64);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, dialogue_rect, [20, 28, 64], [240, 240, 248]);
        st.lines = vec![line("もう出発する感じか？", dialogue_rect)];
        st.frame_seq = Some(1);
    }
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = spawn_script(&state, immediate_worker(), config, t0);
    let mut now = t0;
    for _ in 0..40 {
        let d = session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        now += d.max(Duration::from_millis(8));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:もう出発する感じか？"))
        {
            break;
        }
    }

    let choice_rect = Rect::from_xywh(40, 20, 260, 44);
    {
        let mut st = state.lock().unwrap();
        draw_box(&mut st.frame, choice_rect, [240, 240, 245], [20, 20, 24]);
        st.lines.push(line("一緒に行こう", choice_rect));
        st.frame_seq = Some(2);
    }
    now += Duration::from_millis(150);
    session.step_once(now);

    for _ in 0..20 {
        now += Duration::from_millis(150);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(2));
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう"))
        {
            break;
        }
    }
    assert!(
        state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "EN:一緒に行こう")),
        "new UI outside static dialogue must still probe once settled even if frame_sequence stops advancing"
    );
    session.shutdown();
}
