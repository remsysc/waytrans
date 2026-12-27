use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::live::{LiveSession, LiveSessionConfig, SelfCaptureGuard, TranslationWorker};
use waytrans_core::tracking::StickySubtitle;
use waytrans_core::types::{
    DialogueBlock, Frame, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, Rect, Result,
    ScreenCapture,
};

const DIALOGUE_JA: &str = "対シャドウ兵器と聞いた時は、もっとゴツいものを想像していたが…";

#[derive(Clone)]
struct JitterScene {
    width: u32,
    height: u32,
    base_bg: [u8; 3],
    box_rect: Rect,
    box_bg: [u8; 3],
    dialogue: Rect,
    dialogue_fg: [u8; 3],
    /// Uniform additive drift applied to every captured pixel inside the covered dialogue box.
    covered_noise: i16,
    /// Localized post-composite drift inside the covered dialogue box.
    localized_glitch: Option<(Rect, i16)>,
    /// Large flash in an uncovered corner used to request a masked OCR scan without touching
    /// the covered dialogue box or its border ring.
    flash: Option<[u8; 3]>,
    /// Return a persistent exposed left-edge OCR fragment while the dialogue is masked.
    edge_fragment: Option<(&'static str, Rect)>,
    ocr_jitter: bool,
    ocr_jitter_phase: usize,
    ocr_calls: usize,
    overlay_rects: Vec<Rect>,
    overlay_visible: bool,
    renders: Vec<Vec<String>>,
    visibility_events: Vec<bool>,
}

impl JitterScene {
    fn new() -> Self {
        Self {
            width: 1000,
            height: 420,
            base_bg: [26, 24, 22],
            box_rect: Rect::from_xywh(50, 112, 900, 150),
            box_bg: [112, 98, 66],
            dialogue: Rect::from_xywh(260, 184, 640, 58),
            dialogue_fg: [250, 250, 242],
            covered_noise: 0,
            localized_glitch: None,
            flash: None,
            edge_fragment: None,
            ocr_jitter: false,
            ocr_jitter_phase: 0,
            ocr_calls: 0,
            overlay_rects: Vec::new(),
            overlay_visible: true,
            renders: Vec::new(),
            visibility_events: Vec::new(),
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
        let add = |buf: &mut [u8], r: Rect, delta: i16| {
            let x0 = r.left.clamp(0, w as i32) as usize;
            let x1 = r.right.clamp(0, w as i32) as usize;
            let y0 = r.top.clamp(0, h as i32) as usize;
            let y1 = r.bottom.clamp(0, h as i32) as usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = (y * w + x) * 3;
                    for c in 0..3 {
                        let v = buf[idx + c] as i16 + delta;
                        buf[idx + c] = v.clamp(0, 255) as u8;
                    }
                }
            }
        };
        if let Some(color) = self.flash {
            fill(&mut rgb, Rect::from_xywh(0, 0, 220, 90), color);
        }
        fill(&mut rgb, self.box_rect, self.box_bg);
        let body = Rect::from_xywh(
            self.dialogue.left + 6,
            self.dialogue.top + 10,
            (self.dialogue.width() - 12).max(6),
            ((self.dialogue.height() * 56) / 100).max(14),
        );
        fill(&mut rgb, body, self.dialogue_fg);
        if include_overlay && self.overlay_visible {
            for r in &self.overlay_rects {
                let alpha = 254u32;
                let inv = 255 - alpha;
                let color = self.box_bg;
                let x0 = r.left.clamp(0, w as i32) as usize;
                let x1 = r.right.clamp(0, w as i32) as usize;
                let y0 = r.top.clamp(0, h as i32) as usize;
                let y1 = r.bottom.clamp(0, h as i32) as usize;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let idx = (y * w + x) * 3;
                        for c in 0..3 {
                            let src = color[c] as u32;
                            let dst = rgb[idx + c] as u32;
                            rgb[idx + c] = ((src * alpha + dst * inv + 127) / 255) as u8;
                        }
                    }
                }
            }
        }
        if self.covered_noise != 0 {
            add(&mut rgb, self.dialogue, self.covered_noise);
        }
        if let Some((rect, delta)) = self.localized_glitch {
            add(&mut rgb, rect, delta);
        }
        Frame::new(self.width, self.height, rgb)
    }

    fn jitter_offset(&mut self) -> (i32, i32) {
        if !self.ocr_jitter {
            return (0, 0);
        }
        const OFFSETS: [(i32, i32); 4] = [(4, 0), (0, 4), (-4, 0), (0, -4)];
        let off = OFFSETS[self.ocr_jitter_phase % OFFSETS.len()];
        self.ocr_jitter_phase += 1;
        off
    }
}

struct JitterCapture {
    state: Arc<Mutex<JitterScene>>,
}

impl ScreenCapture for JitterCapture {
    fn capture(&mut self) -> Result<Frame> {
        let st = self.state.lock().unwrap();
        Ok(st.render_frame(true))
    }

    fn capture_fresh(&mut self, _timeout: Duration) -> Result<Frame> {
        self.capture()
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.state.lock().unwrap();
        (0, 0, st.width, st.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        self.scan_geometry()
    }

    fn captures_own_overlay(&self) -> bool {
        true
    }
}

struct JitterOverlay {
    state: Arc<Mutex<JitterScene>>,
}

impl OverlayRenderer for JitterOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        _scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        let mut rects = Vec::new();
        let mut masks = Vec::new();
        for item in items.iter() {
            let w = item.actual_w.max(item.src_w + 16);
            let h = item
                .est_height
                .max((item.src_bottom_mon - item.src_top_mon) + 12);
            let r = Rect::from_xywh(item.pos_x, item.pos_y, w, h);
            rects.push(r);
            masks.push(r);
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

struct JitterOcr {
    state: Arc<Mutex<JitterScene>>,
}

impl OcrEngine for JitterOcr {
    fn read_lines(
        &self,
        _frame: &Frame,
        mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let mut st = self.state.lock().unwrap();
        st.ocr_calls += 1;
        let dialogue = st.dialogue;
        let masked = mask_rects.iter().any(|m| {
            let iw = m.right.min(dialogue.right) - m.left.max(dialogue.left);
            let ih = m.bottom.min(dialogue.bottom) - m.top.max(dialogue.top);
            iw > 0 && ih > 0 && (iw * ih) * 10 >= dialogue.width() * dialogue.height() * 3
        });
        if masked {
            if let Some((text, rect)) = st.edge_fragment {
                return Ok(vec![OcrLine {
                    text: text.to_string(),
                    left: rect.left,
                    top: rect.top,
                    width: rect.width(),
                    height: rect.height(),
                    conf: 95.0,
                }]);
            }
            return Ok(Vec::new());
        }
        let (dx, dy) = st.jitter_offset();
        Ok(vec![OcrLine {
            text: DIALOGUE_JA.to_string(),
            left: dialogue.left + dx,
            top: dialogue.top + dy,
            width: dialogue.width(),
            height: dialogue.height(),
            conf: 95.0,
        }])
    }
}

type JitterSession = LiveSession<JitterCapture, JitterOcr, JitterOverlay>;

fn spawn_jitter_session(state: &Arc<Mutex<JitterScene>>, t0: Instant) -> JitterSession {
    LiveSession::with_worker(
        JitterCapture {
            state: Arc::clone(state),
        },
        JitterOcr {
            state: Arc::clone(state),
        },
        JitterOverlay {
            state: Arc::clone(state),
        },
        TranslationWorker::spawn_with_fn(|req| {
            req.context_blocks
                .iter()
                .map(|b| format!("TR:{}", b.combined_text))
                .collect()
        }),
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
        t0,
    )
}

fn wait_for_render_count(
    session: &mut JitterSession,
    state: &Arc<Mutex<JitterScene>>,
    start: Instant,
    expected: usize,
) -> Instant {
    let mut now = start;
    for _ in 0..60 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(4));
        now += Duration::from_millis(30);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == expected)
            .unwrap_or(false)
        {
            return now;
        }
    }
    panic!(
        "initial render did not appear; renders={:?}",
        state.lock().unwrap().renders
    );
}

#[test]
fn static_self_capture_uniform_covered_noise_and_ocr_jitter_never_blinks() {
    let state = Arc::new(Mutex::new(JitterScene::new()));
    let t0 = Instant::now();
    let mut session = spawn_jitter_session(&state, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
        st.ocr_jitter = true;
    }

    for step in 0..16 {
        {
            let mut st = state.lock().unwrap();
            st.covered_noise = if step % 2 == 0 { 2 } else { 3 };
        }
        session.tick(now);
        now += Duration::from_millis(120);
    }

    let st = state.lock().unwrap();
    let hides = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(
        hides, 0,
        "broad uniform covered noise must not trigger self-capture peeks/blinks; visibility={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.renders.len(),
        0,
        "static dialogue with covered noise must not re-render: {:?}",
        st.renders
    );
    assert_eq!(
        st.ocr_calls, 0,
        "static dialogue with broad uniform covered noise must not run extra OCR"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn localized_covered_change_with_same_text_bbox_jitter_does_not_shift_rerender() {
    let state = Arc::new(Mutex::new(JitterScene::new()));
    let t0 = Instant::now();
    let mut session = spawn_jitter_session(&state, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
        st.ocr_jitter = true;
        // Localized covered drift (not broad uniform noise): allowed to trigger a peek.
        st.localized_glitch = Some((Rect::from_xywh(300, 190, 150, 42), 3));
    }

    let mut max_hides = 0usize;
    for _ in 0..18 {
        session.tick(now);
        now += Duration::from_millis(120);
        let hides = state
            .lock()
            .unwrap()
            .visibility_events
            .iter()
            .filter(|&&v| !v)
            .count();
        max_hides = max_hides.max(hides);
    }

    let st = state.lock().unwrap();
    assert!(
        max_hides >= 1,
        "localized covered change must still trigger an inplace peek"
    );
    assert_eq!(
        max_hides, 1,
        "same-text OCR bbox jitter must not retrigger peeks after backoff; visibility={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.renders.len(),
        0,
        "same-text OCR bbox jitter must not recompute placement or re-render: {:?}",
        st.renders
    );
    assert_eq!(
        st.ocr_calls, 1,
        "only the single legitimate peek should run OCR"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn persistent_masked_edge_fragment_and_jitter_never_retriggers_intrusion_peek() {
    let state = Arc::new(Mutex::new(JitterScene::new()));
    let t0 = Instant::now();
    let mut session = spawn_jitter_session(&state, t0);
    let mut now = wait_for_render_count(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
    }

    // Alternate two nearby fragments of the sticky dialogue line and an unrelated background
    // flash, forcing a masked OCR scan on every tick without letting the fragment stabilize
    // into a new subtitle block.
    for step in 0..10 {
        {
            let mut st = state.lock().unwrap();
            st.flash = if step % 2 == 0 {
                Some([225, 205, 48])
            } else {
                None
            };
            let (text, rect) = if step % 2 == 0 {
                ("対シャドウ兵器と", Rect::from_xywh(80, 184, 180, 58))
            } else {
                ("対シャドウ兵器", Rect::from_xywh(39, 188, 205, 54))
            };
            st.edge_fragment = Some((text, rect));
        }
        session.tick(now);
        now += Duration::from_millis(650);
    }

    let st = state.lock().unwrap();
    let hides = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(
        hides, 0,
        "persistent sticky-text edge fragments must never trigger intrusion peeks; visibility={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.renders.len(),
        0,
        "persistent sticky-text edge fragments must not render extra subtitles: {:?}",
        st.renders
    );
    drop(st);
    session.shutdown();
}

fn test_sticky(text: &str, rect: Rect) -> StickySubtitle {
    StickySubtitle {
        bg_patch: None,
        source_text: text.to_string(),
        trans: format!("TR:{text}"),
        src_rect: rect,
        pos_x: rect.left,
        pos_y: rect.top,
        font_size: 22,
        max_width: rect.width(),
        est_height: rect.height(),
        src_patch_sig: Some(vec![1; 256]),
        border_sig: None,
        bg_rgba: None,
        bg_gradient: None,
        text_style: None,
        surface_palette: Default::default(),
        underlay_sig: None,
        right_tail_sig: None,
        mask_mode: waytrans_core::types::MaskMode::InkPatch,
        miss_count: 0,
    }
}

fn intrusion_block(text: &str, rect: Rect) -> DialogueBlock {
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

#[test]
fn persistent_intrusion_with_jitter_or_fragments_does_not_retrigger_after_backoff() {
    let t0 = Instant::now();
    let mut guard = SelfCaptureGuard::new(t0);
    let sticky = test_sticky(DIALOGUE_JA, Rect::from_xywh(300, 230, 600, 50));
    let persistent_hit = intrusion_block("別の選択肢", Rect::from_xywh(120, 230, 170, 50));
    assert!(
        guard.should_peek_for_intrusion(
            &[sticky.clone()],
            std::slice::from_ref(&persistent_hit),
            t0
        ),
        "first genuinely new nearby hit must trigger an intrusion peek"
    );
    guard.record_peek_backoff(t0);
    assert!(
        !guard.should_peek_for_underlay(t0 + Duration::from_millis(1200)),
        "peek backoff must gate underlay peeks until its deadline"
    );
    let jittered_hit = intrusion_block("別の 選択肢", Rect::from_xywh(124, 232, 174, 52));
    assert!(
        !guard.should_peek_for_intrusion(
            &[sticky.clone()],
            &[jittered_hit],
            t0 + Duration::from_secs(4)
        ),
        "persistent OCR hit with coordinate/whitespace jitter must not retrigger after backoff"
    );

    let edge_fragment = intrusion_block("対シャドウ兵器と", Rect::from_xywh(110, 230, 180, 50));
    assert!(
        !guard.should_peek_for_intrusion(
            &[sticky.clone()],
            &[edge_fragment],
            t0 + Duration::from_secs(4)
        ),
        "sticky-text edge fragments must not count as intrusion hits"
    );
    let nameplate = intrusion_block("真田 明彦", Rect::from_xywh(300, 190, 170, 32));
    assert!(
        !guard.should_peek_for_intrusion(
            &[sticky.clone()],
            &[nameplate],
            t0 + Duration::from_secs(4)
        ),
        "speaker row above the dialogue must not count as an intrusion hit"
    );

    let new_hit = intrusion_block("雪子に", Rect::from_xywh(100, 230, 190, 50));
    assert!(
        guard.should_peek_for_intrusion(&[sticky], &[new_hit], t0 + Duration::from_secs(4)),
        "a genuinely new adjacent fragment must still trigger an intrusion peek"
    );
}
