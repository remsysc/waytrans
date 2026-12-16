use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::appearance::SELF_CAPTURE_UNDERLAY_ALPHA;
use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::types::{
    Frame, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, OverlayStyle, Rect, Result,
    ScreenCapture,
};

#[derive(Clone)]
struct Region {
    text: String,
    rect: Rect,
    fg: [u8; 3],
    visible: bool,
}

struct AlphaScene {
    width: u32,
    height: u32,
    base_bg: [u8; 3],
    box_rect: Rect,
    box_bg: [u8; 3],
    speaker: Region,
    dialogue: Region,
    extra_ink: Vec<(Rect, [u8; 3])>,
    shimmer: Vec<(Rect, [u8; 3])>,
    overlay_rects: Vec<(Rect, [u8; 3], u8)>,
    overlay_extra_w: i32,
    overlay_visible: bool,
    renders: Vec<Vec<String>>,
    rendered_alphas: Vec<u8>,
    visibility_events: Vec<bool>,
    ocr_calls: usize,
}

impl AlphaScene {
    fn progression() -> Self {
        Self {
            width: 1000,
            height: 420,
            base_bg: [28, 24, 20],
            box_rect: Rect::from_xywh(50, 112, 900, 150),
            box_bg: [112, 98, 66],
            speaker: Region {
                text: "花村陽介".into(),
                rect: Rect::from_xywh(72, 124, 280, 46),
                fg: [248, 246, 236],
                visible: true,
            },
            dialogue: Region {
                text: "明日は日曜だし、朝イチでジュネスに集合な!".into(),
                rect: Rect::from_xywh(88, 184, 700, 58),
                fg: [250, 250, 242],
                visible: true,
            },
            extra_ink: Vec::new(),
            shimmer: Vec::new(),
            overlay_rects: Vec::new(),
            overlay_extra_w: 0,
            overlay_visible: true,
            renders: Vec::new(),
            rendered_alphas: Vec::new(),
            visibility_events: Vec::new(),
            ocr_calls: 0,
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
        let blend = |buf: &mut [u8], r: Rect, color: [u8; 3], alpha: u8| {
            let x0 = r.left.clamp(0, w as i32) as usize;
            let x1 = r.right.clamp(0, w as i32) as usize;
            let y0 = r.top.clamp(0, h as i32) as usize;
            let y1 = r.bottom.clamp(0, h as i32) as usize;
            let a = alpha as u32;
            let inv = 255 - a;
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = (y * w + x) * 3;
                    for c in 0..3 {
                        let src = color[c] as u32;
                        let dst = buf[idx + c] as u32;
                        buf[idx + c] = ((src * a + dst * inv + 127) / 255) as u8;
                    }
                }
            }
        };
        fill(&mut rgb, self.box_rect, self.box_bg);
        for (r, c) in &self.shimmer {
            fill(&mut rgb, *r, *c);
        }
        for reg in [&self.speaker, &self.dialogue] {
            if !reg.visible {
                continue;
            }
            let body = Rect::from_xywh(
                reg.rect.left + 6,
                reg.rect.top + 6,
                (reg.rect.width() - 12).max(6),
                (reg.rect.height() - 12).max(6),
            );
            fill(&mut rgb, body, reg.fg);
        }
        for (r, c) in &self.extra_ink {
            fill(&mut rgb, *r, *c);
        }
        if include_overlay && self.overlay_visible {
            for &(r, c, a) in &self.overlay_rects {
                blend(&mut rgb, r, c, a);
                let stripe = Rect::from_xywh(
                    r.left + 12,
                    r.top + (r.height() / 2 - 5).max(4),
                    (r.width() - 24).max(4),
                    10,
                );
                blend(&mut rgb, stripe, [246, 248, 255], 255);
            }
        }
        Frame::new(self.width, self.height, rgb)
    }
}

struct AlphaCapture {
    state: Arc<Mutex<AlphaScene>>,
    captures_overlay: bool,
}

impl ScreenCapture for AlphaCapture {
    fn capture(&mut self) -> Result<Frame> {
        let st = self.state.lock().unwrap();
        Ok(st.render_frame(self.captures_overlay))
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.state.lock().unwrap();
        (0, 0, st.width, st.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        self.scan_geometry()
    }

    fn captures_own_overlay(&self) -> bool {
        self.captures_overlay
    }
}

struct AlphaOverlay {
    state: Arc<Mutex<AlphaScene>>,
}

impl OverlayRenderer for AlphaOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        style: OverlayStyle,
        _scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        let mut rects = Vec::new();
        let mut masks = Vec::new();
        for item in items.iter() {
            let color = item
                .bg_gradient
                .map(|g| g.sample(0.5, 0.5))
                .or_else(|| item.bg_rgba.map(|c| [c[0], c[1], c[2]]))
                .unwrap_or([24, 26, 34]);
            let alpha = if style == OverlayStyle::Inplace {
                item.bg_rgba.map(|c| c[3]).unwrap_or(255)
            } else {
                0
            };
            st.rendered_alphas.push(alpha);
            let w = item.actual_w.max(item.src_w) + st.overlay_extra_w;
            let r = Rect::from_xywh(item.pos_x, item.pos_y, w, item.est_height);
            if style == OverlayStyle::Inplace && alpha > 0 {
                rects.push((r, color, alpha));
                masks.push(r);
            }
        }
        st.renders
            .push(items.iter().map(|i| i.trans.clone()).collect());
        st.overlay_rects = rects;
        Ok(masks)
    }

    fn set_visible(&mut self, visible: bool) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.overlay_visible = visible;
        st.visibility_events.push(visible);
        Ok(())
    }
}

struct SceneOcr {
    state: Arc<Mutex<AlphaScene>>,
}

impl OcrEngine for SceneOcr {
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
        let mut out = Vec::new();
        for reg in [&st.speaker, &st.dialogue] {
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
            let sx = (reg.rect.left + 8).clamp(0, frame.width as i32 - 1) as usize;
            let sy = (reg.rect.top + 12).clamp(0, frame.height as i32 - 1) as usize;
            let idx = (sy * frame.width as usize + sx) * 3;
            let px = [frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]];
            let diff = px[0].abs_diff(reg.fg[0]) as u32
                + px[1].abs_diff(reg.fg[1]) as u32
                + px[2].abs_diff(reg.fg[2]) as u32;
            if diff < 30 {
                out.push(OcrLine {
                    text: reg.text.clone(),
                    left: reg.rect.left,
                    top: reg.rect.top,
                    width: reg.rect.width(),
                    height: reg.rect.height(),
                    conf: 95.0,
                });
            }
        }
        Ok(out)
    }
}

fn scene_translation(text: &str) -> String {
    match text.trim() {
        "花村陽介" => "Yosuke Hanamura".into(),
        "里中千枝" => "Chie Satonaka".into(),
        "明日は日曜だし、朝イチでジュネスに集合な!" => {
            "Tomorrow is Sunday, so let's all meet at Junes first thing!".into()
        }
        "日曜の朝はジュネス集合な!" => "Let's meet at Junes on Sunday morning!".into(),
        "しかもなんか、バラエティ" => "And it's like some random variety show".into(),
        "しかもなんか、バラエティ番組みたいな" => {
            "And it's like some kind of variety show.".into()
        }
        other => format!("EN:{other}"),
    }
}

type ProgressionSession = LiveSession<AlphaCapture, SceneOcr, AlphaOverlay>;

fn spawn_progression_session(
    state: &Arc<Mutex<AlphaScene>>,
    captures_overlay: bool,
    t0: Instant,
) -> ProgressionSession {
    LiveSession::with_worker(
        AlphaCapture {
            state: Arc::clone(state),
            captures_overlay,
        },
        SceneOcr {
            state: Arc::clone(state),
        },
        AlphaOverlay {
            state: Arc::clone(state),
        },
        TranslationWorker::spawn_with_fn(|req| {
            req.context_blocks
                .iter()
                .map(|b| scene_translation(&b.combined_text))
                .collect()
        }),
        None,
        LiveSessionConfig::new(
            "ja",
            "en",
            11,
            OverlayStyle::Inplace,
            Duration::from_millis(120),
        ),
        t0,
    )
}

fn wait_for_render_count(
    session: &mut ProgressionSession,
    state: &Arc<Mutex<AlphaScene>>,
    start: Instant,
    expected: usize,
) -> Instant {
    let mut now = start;
    for _ in 0..40 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(30);
        let done = state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == expected)
            .unwrap_or(false);
        if done {
            return now;
        }
    }
    now
}

#[test]
fn same_box_dialogue_progresses_immediately_with_single_underlay_peek() {
    let state = Arc::new(Mutex::new(AlphaScene::progression()));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, true, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 2);
    let initial_alphas = state.lock().unwrap().rendered_alphas.clone();
    assert!(!initial_alphas.is_empty());
    assert!(
        initial_alphas.iter().all(|&a| a == SELF_CAPTURE_UNDERLAY_ALPHA),
        "self-capturing inplace patches must use {SELF_CAPTURE_UNDERLAY_ALPHA} alpha, got {initial_alphas:?}"
    );
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.rendered_alphas.clear();
    }
    for _ in 0..4 {
        session.tick(now);
        now += Duration::from_millis(40);
    }
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.renders.len(),
            0,
            "idle pre-change ticks must not re-render"
        );
        assert_eq!(
            st.visibility_events.len(),
            0,
            "idle pre-change ticks must not blink"
        );
    }
    {
        let mut st = state.lock().unwrap();
        st.dialogue.text = "日曜の朝はジュネス集合な!".into();
        st.dialogue.rect = Rect::from_xywh(88, 184, 420, 58);
    }
    let change_tick = now;
    let deadline = now + Duration::from_millis(700);
    let mut updated_at = None;
    let mut ticks_used = 0usize;
    while now <= deadline {
        session.tick(now);
        ticks_used += 1;
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(40);
        let last = state.lock().unwrap().renders.last().cloned();
        if last.as_ref().is_some_and(|r| {
            r.len() == 2
                && r.contains(&"Yosuke Hanamura".to_string())
                && r.contains(&scene_translation("日曜の朝はジュネス集合な!"))
        }) {
            updated_at = Some(now);
            break;
        }
    }
    assert!(
        updated_at.is_some() && ticks_used <= 5,
        "same-box progression should update within 5 ticks (used {ticks_used}); change_tick={change_tick:?} now={now:?} renders={:?}",
        state.lock().unwrap().renders
    );
    let alphas_after_change = state.lock().unwrap().rendered_alphas.clone();
    assert!(
        alphas_after_change.iter().all(|&a| a == SELF_CAPTURE_UNDERLAY_ALPHA),
        "inplace alpha must stay {SELF_CAPTURE_UNDERLAY_ALPHA} after progression: {alphas_after_change:?}"
    );
    {
        let mut st = state.lock().unwrap();
        let hide_count = st.visibility_events.iter().filter(|&&v| !v).count();
        assert_eq!(
            hide_count, 0,
            "selective peek must progress dialogue without global hide-blinks: {:?}",
            st.visibility_events
        );
        assert!(
            st.renders
                .iter()
                .all(|r| r.contains(&"Yosuke Hanamura".to_string())),
            "unchanged speaker nameplate must stay visible during selective peek: {:?}",
            st.renders
        );
        st.renders.clear();
        st.visibility_events.clear();
    }
    for _ in 0..5 {
        session.tick(now);
        now += Duration::from_millis(150);
    }
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.renders.len(),
            0,
            "post-change idle ticks must not re-render"
        );
        assert_eq!(
            st.visibility_events.len(),
            0,
            "post-change idle ticks must not blink"
        );
    }
    session.shutdown();
}

#[test]
fn alpha_scene_static_and_shimmer_ticks_have_zero_blinks_and_renders() {
    let state = Arc::new(Mutex::new(AlphaScene::progression()));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, true, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 2);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
    }
    for step in 0..12 {
        {
            let mut st = state.lock().unwrap();
            if step < 4 {
                st.shimmer.clear();
            } else {
                let bump = if step % 2 == 0 { 2 } else { -2 };
                let b = st.box_bg;
                let s = |v: u8| (v as i32 + bump).clamp(0, 255) as u8;
                st.shimmer = vec![
                    (
                        Rect::from_xywh(88, 184, 700, 4),
                        [s(b[0]), s(b[1]), s(b[2])],
                    ),
                    (
                        Rect::from_xywh(60, 250, 240, 8),
                        [s(b[0]), s(b[1]), s(b[2])],
                    ),
                ];
            }
        }
        session.tick(now);
        now += Duration::from_millis(120);
    }
    let st = state.lock().unwrap();
    assert_eq!(
        st.renders.len(),
        0,
        "static and shimmer ticks must not render: {:?}",
        st.renders
    );
    assert_eq!(
        st.visibility_events.len(),
        0,
        "static and shimmer ticks must not blink: {:?}",
        st.visibility_events
    );
    drop(st);
    session.shutdown();
}

#[test]
fn excluded_overlay_backend_uses_opaque_alpha_and_never_blinks() {
    let state = Arc::new(Mutex::new(AlphaScene::progression()));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, false, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 2);
    let alphas = state.lock().unwrap().rendered_alphas.clone();
    assert!(
        !alphas.is_empty() && alphas.iter().all(|&a| a == 255),
        "overlay-excluding backend must receive opaque alpha 255: {alphas:?}"
    );
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.dialogue.text = "日曜の朝はジュネス集合な!".into();
        st.dialogue.rect = Rect::from_xywh(88, 184, 420, 58);
    }
    let mut updated = false;
    for _ in 0..5 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(120);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == 2 && r.contains(&scene_translation("日曜の朝はジュネス集合な!")))
            .unwrap_or(false)
        {
            updated = true;
            break;
        }
    }
    assert!(
        updated,
        "excluded backend should update on visible frame changes"
    );
    let st = state.lock().unwrap();
    assert_eq!(
        st.visibility_events.len(),
        0,
        "excluded backend must never hide overlay"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn dark_on_light_same_box_progression_is_detected_by_minmax_underlay_sensor() {
    let mut scene = AlphaScene::progression();
    scene.box_bg = [248, 152, 16];
    scene.speaker.fg = [24, 20, 16];
    scene.dialogue.visible = false;
    let state = Arc::new(Mutex::new(scene));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, true, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        assert_eq!(
            st.renders.last(),
            Some(&vec!["Yosuke Hanamura".to_string()])
        );
        st.renders.clear();
        st.visibility_events.clear();
        st.speaker.text = "里中千枝".into();
        st.speaker.rect = Rect::from_xywh(72, 124, 180, 46);
    }
    let mut updated = false;
    for _ in 0..8 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(40);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r == &vec!["Chie Satonaka".to_string()])
        {
            updated = true;
            break;
        }
    }
    assert!(
        updated,
        "dark-on-light nameplate change must trigger underlay peek; renders={:?}",
        state.lock().unwrap().renders
    );
    let hide_count = state
        .lock()
        .unwrap()
        .visibility_events
        .iter()
        .filter(|&&v| !v)
        .count();
    assert_eq!(hide_count, 1);
    session.shutdown();
}

#[test]
fn typewriter_same_box_progression_evicts_old_line_and_waits_for_complete_sentence() {
    let state = Arc::new(Mutex::new(AlphaScene::progression()));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, true, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 2);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.dialogue.text = "日曜の朝は".into();
        st.dialogue.rect = Rect::from_xywh(88, 184, 220, 58);
    }
    session.tick(now);
    std::thread::sleep(Duration::from_millis(4));
    now += Duration::from_millis(30);
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.renders.last(),
            Some(&vec!["Yosuke Hanamura".to_string()]),
            "stale previous dialogue must evict immediately while new typewriter line grows"
        );
    }
    {
        let mut st = state.lock().unwrap();
        st.dialogue.text = "日曜の朝はジュネス集合な!".into();
        st.dialogue.rect = Rect::from_xywh(88, 184, 420, 58);
    }
    let mut updated = false;
    for _ in 0..8 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(30);
        if state.lock().unwrap().renders.last().is_some_and(|r| {
            r.contains(&"Yosuke Hanamura".to_string())
                && r.contains(&scene_translation("日曜の朝はジュネス集合な!"))
        }) {
            updated = true;
            break;
        }
    }
    assert!(
        updated,
        "completed typewriter sentence must render; renders={:?}",
        state.lock().unwrap().renders
    );
    let st = state.lock().unwrap();
    assert!(
        !st.renders
            .iter()
            .flatten()
            .any(|t| t.contains("日曜の朝は")),
        "partial typewriter prefix must not be translated: {:?}",
        st.renders
    );
    assert_eq!(
        st.visibility_events.iter().filter(|&&v| !v).count(),
        0,
        "selective peek must progress typewriter dialogue without global hide-blinks: {:?}",
        st.visibility_events
    );
    assert!(
        st.renders
            .iter()
            .all(|r| r.contains(&"Yosuke Hanamura".to_string())),
        "unchanged speaker nameplate must remain rendered during selective peek: {:?}",
        st.renders
    );
    drop(st);
    session.shutdown();
}

#[test]
fn right_tail_growth_past_wider_inplace_overlay_evicts_stale_partial_subtitle() {
    let mut scene = AlphaScene::progression();
    scene.dialogue.text = "しかもなんか、バラエティ".into();
    scene.dialogue.rect = Rect::from_xywh(88, 184, 300, 48);
    scene.overlay_extra_w = 140;
    let state = Arc::new(Mutex::new(scene));
    let t0 = Instant::now();
    let mut session = spawn_progression_session(&state, true, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 2);
    {
        let mut st = state.lock().unwrap();
        assert!(
            st.renders
                .last()
                .is_some_and(|r| r.contains(&scene_translation("しかもなんか、バラエティ"))),
            "initial partial line should render: {:?}",
            st.renders
        );
        st.renders.clear();
        st.visibility_events.clear();
        let ov_right = st
            .overlay_rects
            .last()
            .map(|(r, _, _)| r.right)
            .unwrap_or(528);
        // Now the right tail ("番組みたいな") finishes revealing immediately past the wider
        // English overlay while the covered left portion (88..388) remains 100% pixel-identical.
        st.dialogue.text = "しかもなんか、バラエティ番組みたいな".into();
        st.extra_ink.push((
            Rect::from_xywh(ov_right + 4, 190, 150, 36),
            [250, 250, 242],
        ));
    }

    let mut updated = false;
    for _ in 0..12 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(80);
        if state.lock().unwrap().renders.last().is_some_and(|r| {
            r.contains(&scene_translation("しかもなんか、バラエティ番組みたいな"))
        }) {
            updated = true;
            break;
        }
    }
    assert!(
        updated,
        "stale partial inplace overlay must be evicted when right tail grows past wider overlay; renders={:?}",
        state.lock().unwrap().renders
    );
    session.shutdown();
}
