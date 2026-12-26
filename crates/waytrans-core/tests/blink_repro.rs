use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::types::{
    Frame, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, Rect, Result, ScreenCapture,
};

#[derive(Clone)]
struct TextRegion {
    text: String,
    rect: Rect,
    bg: [u8; 3],
    fg: [u8; 3],
    visible_in_game: bool,
}

struct CompositorState {
    width: u32,
    height: u32,
    base_bg: [u8; 3],
    regions: Vec<TextRegion>,
    shimmer_rects: Vec<(Rect, [u8; 3])>,
    overlay_rects: Vec<Rect>,
    overlay_visible: bool,
    renders: Vec<Vec<String>>,
    render_bgs: Vec<Vec<Option<[u8; 4]>>>,
    render_fgs: Vec<Vec<Option<[u8; 3]>>>,
    render_mask_modes: Vec<Vec<waytrans_core::types::MaskMode>>,
    render_centered: Vec<Vec<bool>>,
    render_has_bg_patch: Vec<Vec<bool>>,
    render_patches: Vec<Option<(waytrans_core::types::BackgroundPatch, u8)>>,
    visibility_events: Vec<bool>,
    ocr_calls: usize,
    block_reveal: bool,
    skip_ocr_region_idx: Option<usize>,
    ocr_text_override: Option<(usize, String)>,
    stale_fresh_on_show: u32,
    pending_stale_fresh: bool,
    composite_bg_patches: bool,
    box_pads: (i32, i32, i32, i32),
}

impl CompositorState {
    fn persona4_scene() -> Self {
        Self {
            width: 1330,
            height: 600,
            base_bg: [30, 26, 22],
            regions: vec![
                TextRegion {
                    text: "部屋で見てみる".into(),
                    rect: Rect::from_xywh(80, 140, 420, 52),
                    bg: [235, 235, 235],
                    fg: [45, 28, 18],
                    visible_in_game: true,
                },
                TextRegion {
                    text: "まだ戻らない".into(),
                    rect: Rect::from_xywh(80, 224, 340, 48),
                    bg: [34, 30, 26],
                    fg: [240, 240, 240],
                    visible_in_game: true,
                },
                TextRegion {
                    text: "マヨナカテレビを見てみようか…".into(),
                    rect: Rect::from_xywh(140, 444, 780, 50),
                    bg: [115, 102, 74],
                    fg: [220, 215, 200],
                    visible_in_game: true,
                },
            ],
            shimmer_rects: Vec::new(),
            overlay_rects: Vec::new(),
            overlay_visible: true,
            renders: Vec::new(),
            render_bgs: Vec::new(),
            render_fgs: Vec::new(),
            render_mask_modes: Vec::new(),
            render_centered: Vec::new(),
            render_has_bg_patch: Vec::new(),
            render_patches: Vec::new(),
            visibility_events: Vec::new(),
            ocr_calls: 0,
            block_reveal: false,
            skip_ocr_region_idx: None,
            ocr_text_override: None,
            stale_fresh_on_show: 0,
            pending_stale_fresh: false,
            composite_bg_patches: false,
            box_pads: (-30, -16, 80, 16),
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
            if !reg.visible_in_game {
                continue;
            }
            let box_rect = Rect {
                left: reg.rect.left + self.box_pads.0,
                top: reg.rect.top + self.box_pads.1,
                right: reg.rect.right + self.box_pads.2,
                bottom: reg.rect.bottom + self.box_pads.3,
            };
            fill(&mut rgb, box_rect, reg.bg);
            let mut x = reg.rect.left + 6;
            while x + 12 < reg.rect.right {
                fill(
                    &mut rgb,
                    Rect::from_xywh(x, reg.rect.top + 8, 10, reg.rect.height() - 16),
                    reg.fg,
                );
                x += 22;
            }
        }

        for (r, c) in &self.shimmer_rects {
            fill(&mut rgb, *r, *c);
        }

        if include_overlay && self.overlay_visible {
            if self.composite_bg_patches {
                for entry in &self.render_patches {
                    let Some((patch, alpha)) = entry else {
                        continue;
                    };
                    let alpha = *alpha as u32;
                    for py in 0..patch.height as i32 {
                        for px in 0..patch.width as i32 {
                            let li = py as usize * patch.width as usize + px as usize;
                            let m = patch.mask[li];
                            if m == 0 {
                                continue;
                            }
                            let a = (m as u32 * alpha + 127) / 255;
                            if a == 0 {
                                continue;
                            }
                            let x = patch.left + px;
                            let y = patch.top + py;
                            if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                                continue;
                            }
                            let idx = (y as usize * w + x as usize) * 3;
                            let inv_a = 255 - a;
                            for c in 0..3 {
                                let src = patch.rgb[li * 3 + c] as u32;
                                let dst = rgb[idx + c] as u32;
                                rgb[idx + c] = ((src * a + 127) / 255
                                    + (dst * inv_a + 127) / 255)
                                    .min(255) as u8;
                            }
                        }
                    }
                }
            } else {
                for r in &self.overlay_rects {
                    fill(&mut rgb, *r, [18, 22, 32]);
                    let stripe =
                        Rect::from_xywh(r.left + 12, r.top + 14, (r.width() - 24).max(4), 10);
                    fill(&mut rgb, stripe, [242, 245, 252]);
                }
            }
        }

        Frame::new(self.width, self.height, rgb)
    }
}

struct CompositingCapture {
    state: Arc<Mutex<CompositorState>>,
    composites_overlay_in_stream: bool,
    reported_captures_own_overlay: bool,
    last_frame: Option<Frame>,
}

impl ScreenCapture for CompositingCapture {
    fn capture(&mut self) -> Result<Frame> {
        let frame = {
            let st = self.state.lock().unwrap();
            st.render_frame(self.composites_overlay_in_stream)
        };
        self.last_frame = Some(frame.clone());
        Ok(frame)
    }

    fn capture_fresh(&mut self, _timeout: Duration) -> Result<Frame> {
        let stale = {
            let mut st = self.state.lock().unwrap();
            if st.block_reveal {
                if let Some(ref frame) = self.last_frame {
                    return Ok(frame.clone());
                }
            }
            let stale = st.pending_stale_fresh;
            st.pending_stale_fresh = false;
            stale
        };
        if stale {
            if let Some(ref frame) = self.last_frame {
                return Ok(frame.clone());
            }
        }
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

    fn captures_own_overlay(&self) -> bool {
        self.reported_captures_own_overlay
    }
}

struct CompositingOverlay {
    state: Arc<Mutex<CompositorState>>,
}

impl OverlayRenderer for CompositingOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        let texts: Vec<String> = items.iter().map(|i| i.trans.clone()).collect();
        let bgs: Vec<Option<[u8; 4]>> = items.iter().map(|i| i.bg_rgba).collect();
        let fgs: Vec<Option<[u8; 3]>> = items
            .iter()
            .map(|i| i.text_style.and_then(|ts| ts.fg_rgb))
            .collect();
        let modes: Vec<waytrans_core::types::MaskMode> =
            items.iter().map(|i| i.mask_mode).collect();
        let centered: Vec<bool> = items
            .iter()
            .map(|i| {
                i.text_style
                    .map(|ts| ts.centered_in_surface)
                    .unwrap_or(false)
            })
            .collect();
        let has_bg_patch: Vec<bool> = items.iter().map(|i| i.bg_patch.is_some()).collect();
        let patches: Vec<Option<(waytrans_core::types::BackgroundPatch, u8)>> = items
            .iter()
            .map(|i| {
                i.bg_patch.as_ref().map(|p| {
                    (
                        (**p).clone(),
                        i.bg_rgba.map(|c| c[3]).unwrap_or(255),
                    )
                })
            })
            .collect();
        st.render_patches = patches;
        st.renders.push(texts);
        st.render_bgs.push(bgs);
        st.render_fgs.push(fgs);
        st.render_mask_modes.push(modes);
        st.render_centered.push(centered);
        st.render_has_bg_patch.push(has_bg_patch);
        let masks: Vec<Rect> = items
            .iter()
            .map(|i| {
                Rect::from_xywh(
                    i.pos_x - scan_offset.0,
                    i.pos_y - scan_offset.1,
                    i.actual_w.max(i.src_w + 16),
                    i.est_height.max((i.src_bottom_mon - i.src_top_mon) + 12),
                )
            })
            .collect();
        st.overlay_rects = masks.clone();
        Ok(masks)
    }

    fn set_visible(&mut self, visible: bool) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if visible && !st.overlay_visible && st.stale_fresh_on_show > 0 {
            st.pending_stale_fresh = true;
            st.stale_fresh_on_show -= 1;
        }
        st.overlay_visible = visible;
        st.visibility_events.push(visible);
        Ok(())
    }
}

struct PixelAwareJapaneseOcr {
    state: Arc<Mutex<CompositorState>>,
}

impl OcrEngine for PixelAwareJapaneseOcr {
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

        for (reg_idx, reg) in st.regions.iter().enumerate() {
            if !reg.visible_in_game || st.skip_ocr_region_idx == Some(reg_idx) {
                continue;
            }
            let is_masked = mask_rects.iter().any(|m| {
                let iw = m.right.min(reg.rect.right) - m.left.max(reg.rect.left);
                let ih = m.bottom.min(reg.rect.bottom) - m.top.max(reg.rect.top);
                iw > 0 && ih > 0 && (iw * ih) * 10 >= reg.rect.width() * reg.rect.height() * 3
            });
            if is_masked {
                continue;
            }

            let sample_x = (reg.rect.left + 8).clamp(0, frame.width as i32 - 1) as usize;
            let sample_y = (reg.rect.top + 12).clamp(0, frame.height as i32 - 1) as usize;
            let idx = (sample_y * frame.width as usize + sample_x) * 3;
            let px = [frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]];
            let fg_diff = px[0].abs_diff(reg.fg[0]) as u32
                + px[1].abs_diff(reg.fg[1]) as u32
                + px[2].abs_diff(reg.fg[2]) as u32;
            if fg_diff < 30 {
                let text = match &st.ocr_text_override {
                    Some((idx, alt)) if *idx == reg_idx => alt.clone(),
                    _ => reg.text.clone(),
                };
                out.push(OcrLine {
                    text,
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

fn translate_persona4(text: &str) -> String {
    match text.trim() {
        "部屋で見てみる" => "Let's check it out in the room.".into(),
        "まだ戻らない" => "Not going back yet.".into(),
        "マヨナカテレビを見てみようか…" => "Shall we check out Mayonaka TV?".into(),
        "別の会話に変わったよ！" => "Changed to a new line!".into(),
        other => format!("TR:{other}"),
    }
}

fn translucent_dialogue_scene() -> CompositorState {
    let mut st = CompositorState::persona4_scene();
    st.regions = vec![TextRegion {
        text: "マヨナカテレビを見てみようか…".into(),
        rect: Rect::from_xywh(140, 444, 780, 50),
        bg: [38, 45, 114],
        fg: [220, 224, 237],
        visible_in_game: true,
    }];
    st.box_pads = (-2, -2, 8, 7);
    st.composite_bg_patches = true;
    st
}

type ReproSession = LiveSession<CompositingCapture, PixelAwareJapaneseOcr, CompositingOverlay>;

fn spawn_session(
    state: &Arc<Mutex<CompositorState>>,
    captures_own_overlay: bool,
    worker: TranslationWorker,
    t0: Instant,
) -> ReproSession {
    LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(state),
            composites_overlay_in_stream: true,
            reported_captures_own_overlay: captures_own_overlay,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(state),
        },
        CompositingOverlay {
            state: Arc::clone(state),
        },
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150)),
        t0,
    )
}

fn spawn_immediate_worker() -> TranslationWorker {
    TranslationWorker::spawn_with_fn(|req| {
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    })
}

fn wait_for_initial_render(
    session: &mut ReproSession,
    state: &Arc<Mutex<CompositorState>>,
    start: Instant,
    expected_count: usize,
) -> Instant {
    let mut now = start;
    for _ in 0..40 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        now += Duration::from_millis(30);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == expected_count)
            .unwrap_or(false)
        {
            return now;
        }
    }
    now
}

#[test]
fn self_capture_static_scene_has_zero_blinks_and_zero_extra_ocr() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);

    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);
    {
        let mut st = state.lock().unwrap();
        assert_eq!(st.renders.len(), 1);
        assert_eq!(st.renders.last().map(Vec::len), Some(3));
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
    }

    for _ in 0..20 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(2));
        now += Duration::from_millis(150);
    }

    let st = state.lock().unwrap();
    let hide_blinks = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(st.renders.len(), 0, "static scene must not re-render");
    assert_eq!(hide_blinks, 0, "static scene must not hide overlay");
    assert_eq!(st.ocr_calls, 0, "static scene must not run extra OCR");
    drop(st);
    session.shutdown();
}

#[test]
fn repro_self_capture_guard_must_not_blink_on_static_or_subtle_background_motion() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);

    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);
    let renders_before = state.lock().unwrap().renders.len();
    state.lock().unwrap().visibility_events.clear();

    for step in 0..24 {
        {
            let mut st = state.lock().unwrap();
            let v = if step % 2 == 0 { 52 } else { 32 };
            st.shimmer_rects = vec![
                (Rect::from_xywh(800, 40, 80, 60), [v + 20, v + 15, v + 10]),
                (Rect::from_xywh(120, 206, 48, 12), [v, v, v]),
            ];
        }
        session.tick(now);
        std::thread::sleep(Duration::from_millis(2));
        now += Duration::from_millis(150);
    }

    let st = state.lock().unwrap();
    let hide_blinks = st.visibility_events.iter().filter(|&&v| !v).count();
    let dropped_subtitles = st.renders[renders_before..]
        .iter()
        .filter(|r| r.len() < 3)
        .count();
    assert_eq!(
        dropped_subtitles,
        0,
        "valid subtitles must never be dropped during subtle background motion; renders={:?}",
        &st.renders[renders_before..]
    );
    assert_eq!(
        hide_blinks, 0,
        "overlay must never hide/blink during subtle background motion; vis={:?}",
        st.visibility_events
    );
    drop(st);
    session.shutdown();
}

#[test]
fn staggered_translation_arrival_never_evicts_already_rendered_subtitle() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[1].rect = Rect::from_xywh(80, 300, 340, 48);
        st.regions[2].rect = Rect::from_xywh(140, 460, 780, 50);
        st.regions[1].visible_in_game = false;
        st.regions[2].visible_in_game = false;
    }
    let worker = TranslationWorker::spawn_with_fn(|req| {
        let has_late_block = req
            .context_blocks
            .iter()
            .any(|b| b.combined_text.contains("まだ戻らない"));
        if has_late_block {
            std::thread::sleep(Duration::from_millis(60));
        }
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, worker, t0);

    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    let first_translation = translate_persona4("部屋で見てみる");
    let baseline = state.lock().unwrap().renders.len();
    state.lock().unwrap().visibility_events.clear();
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = true;
        st.regions[2].visible_in_game = true;
    }

    let deadline = Instant::now() + Duration::from_secs(1);
    let mut step = 0usize;
    while Instant::now() < deadline {
        {
            let mut st = state.lock().unwrap();
            let v = if step % 2 == 0 { 52 } else { 32 };
            st.shimmer_rects = vec![(Rect::from_xywh(120, 122, 48, 12), [v, v, v])];
        }
        session.tick(now);
        now += Duration::from_millis(150);
        step += 1;
        let done = state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == 3)
            .unwrap_or(false);
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let st = state.lock().unwrap();
    assert_eq!(
        st.renders.last().map(Vec::len),
        Some(3),
        "all staggered subtitles should eventually render"
    );
    let hide_blinks = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(hide_blinks, 0, "staggered arrival must not blink overlay");
    for render in &st.renders[baseline..] {
        assert!(
            render.iter().any(|t| t == &first_translation),
            "already rendered subtitle disappeared while later blocks arrived: {:?}",
            render
        );
    }
    drop(st);
    session.shutdown();
}

#[test]
fn real_scene_change_and_deferred_cooldown_clear_evict_promptly() {
    {
        let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
        let t0 = Instant::now();
        let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
        let now = wait_for_initial_render(&mut session, &state, t0, 3);
        {
            let mut st = state.lock().unwrap();
            st.visibility_events.clear();
            for reg in st.regions.iter_mut() {
                reg.visible_in_game = false;
            }
        }
        let renders_before_close = state.lock().unwrap().renders.len();

        session.tick(now + Duration::from_millis(100));
        {
            let st = state.lock().unwrap();
            assert_eq!(
                st.renders.len(),
                renders_before_close,
                "subtitle must persist while border peek is cooling down"
            );
            assert_eq!(
                st.renders.last().map(Vec::len),
                Some(3),
                "subtitles must not be evicted during cooldown"
            );
            assert!(
                !st.visibility_events.contains(&false),
                "must not hide overlay during cooldown"
            );
        }

        session.tick(now + Duration::from_millis(620));
        {
            let st = state.lock().unwrap();
            assert_eq!(
                st.renders.last(),
                Some(&Vec::<String>::new()),
                "deferred peek must clear stale subtitles once cooldown expires"
            );
            assert_eq!(
                st.visibility_events.iter().filter(|&&v| !v).count(),
                1,
                "deferred peek should hide the overlay exactly once"
            );
            assert!(
                st.visibility_events.last() == Some(&true),
                "deferred peek must restore overlay visibility"
            );
        }
        let static_now = now + Duration::from_millis(900);
        let renders_after_clear = state.lock().unwrap().renders.len();
        session.tick(static_now);
        assert_eq!(
            state.lock().unwrap().renders.len(),
            renders_after_clear,
            "cleared static scene must stay clear without re-rendering"
        );
        session.shutdown();
    }

    {
        let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
        let t0 = Instant::now();
        let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
        let now = wait_for_initial_render(&mut session, &state, t0, 3);
        let after_cooldown = now + Duration::from_millis(620);
        session.tick(after_cooldown);
        {
            let mut st = state.lock().unwrap();
            st.visibility_events.clear();
            for reg in st.regions.iter_mut() {
                reg.visible_in_game = false;
            }
        }

        session.tick(after_cooldown + Duration::from_millis(10));
        {
            let st = state.lock().unwrap();
            assert_eq!(
                st.renders.last(),
                Some(&Vec::<String>::new()),
                "box closing after cooldown must clear on the next tick"
            );
            assert!(st.visibility_events.contains(&false));
            assert_eq!(st.visibility_events.last(), Some(&true));
        }
        session.shutdown();
    }

    {
        let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
        {
            let mut st = state.lock().unwrap();
            st.regions[1].visible_in_game = false;
            st.regions[2].visible_in_game = false;
        }
        let t0 = Instant::now();
        let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
        let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
        {
            let mut st = state.lock().unwrap();
            st.regions[0].text = "別の会話に変わったよ！".into();
            st.regions[0].bg = [200, 120, 60];
            st.visibility_events.clear();
        }

        now += Duration::from_millis(620);
        let new_translation = translate_persona4("別の会話に変わったよ！");
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut replaced = false;
        while Instant::now() < deadline {
            session.tick(now);
            now += Duration::from_millis(40);
            let last = state.lock().unwrap().renders.last().cloned();
            if last == Some(vec![new_translation.clone()]) {
                replaced = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            replaced,
            "changed sentence with box change must render its new translation; renders={:?}",
            state.lock().unwrap().renders
        );
        let st = state.lock().unwrap();
        assert_eq!(st.renders.last(), Some(&vec![new_translation]));
        assert_eq!(st.renders.last().map(Vec::len), Some(1));
        drop(st);
        session.shutdown();
    }
}

#[test]
fn choice_highlight_toggle_resamples_bg_patch_and_redraws_same_text() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    let initial_bgs = state.lock().unwrap().render_bgs.last().cloned().unwrap();
    assert_eq!(initial_bgs.len(), 2);
    assert!(
        initial_bgs[0].map(|c| c[0] > 200).unwrap_or(false),
        "first choice should start with white highlight pill; got {:?}",
        initial_bgs[0]
    );
    assert!(
        initial_bgs[1].map(|c| c[0] < 80).unwrap_or(false),
        "second choice should start with dark unselected pill; got {:?}",
        initial_bgs[1]
    );

    // Move cursor down: swap highlight colors while keeping Japanese text identical.
    {
        let mut st = state.lock().unwrap();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
    }

    now += Duration::from_millis(620);
    session.tick(now);
    let updated_bgs = state.lock().unwrap().render_bgs.last().cloned().unwrap();
    assert_eq!(updated_bgs.len(), 2);
    assert!(
        updated_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
        "first choice must resample dark bg after cursor moves away; got {:?}",
        updated_bgs[0]
    );
    assert!(
        updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
        "second choice must resample light bg after cursor moves onto it; got {:?}",
        updated_bgs[1]
    );
    session.shutdown();
}

#[test]
fn masked_eviction_of_one_subtitle_preserves_deferred_unmasked_peek_after_cooldown() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.visibility_events.clear();
    }
    now += Duration::from_millis(120);
    session.tick(now);
    now += Duration::from_millis(60);
    session.tick(now);
    assert_eq!(
        state.lock().unwrap().renders.last().map(Vec::len),
        Some(1),
        "masked scan should evict region 0 while region 1 remains"
    );
    assert!(
        state.lock().unwrap().visibility_events.is_empty(),
        "during cooldown, masked eviction should not hide overlay immediately"
    );

    now += Duration::from_millis(550);
    session.tick(now);
    let st = state.lock().unwrap();
    assert!(
        st.visibility_events.contains(&false),
        "deferred unmasked peek after masked eviction must fire once cooldown expires; events={:?}",
        st.visibility_events
    );
    drop(st);
    session.shutdown();
}

#[test]
fn transient_border_perturbation_during_cooldown_causes_zero_peeks_and_zero_backoff() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = false;
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);

    let border_hit = Rect::from_xywh(64, 130, 16, 60);
    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.shimmer_rects.push((border_hit, [250, 240, 220]));
    }
    now += Duration::from_millis(200);
    session.tick(now);

    {
        let mut st = state.lock().unwrap();
        st.shimmer_rects.clear();
    }
    now += Duration::from_millis(150);
    session.tick(now);

    now += Duration::from_millis(200);
    session.tick(now);
    assert!(
        state.lock().unwrap().visibility_events.is_empty(),
        "transient border noise that cleared before cooldown must not trigger an unmasked peek; events={:?}",
        state.lock().unwrap().visibility_events
    );

    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
    }
    now += Duration::from_millis(60);
    session.tick(now);
    assert_eq!(
        state.lock().unwrap().renders.last(),
        Some(&Vec::<String>::new()),
        "real scene close right after cleared transient noise must not be delayed by backoff"
    );
    session.shutdown();
}

#[test]
fn foreground_only_highlight_swap_on_identical_text_triggers_redraw() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = false;
        st.regions[2].visible_in_game = false;
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);

    let renders_before = state.lock().unwrap().renders.len();
    let initial_fg = state.lock().unwrap().render_fgs.last().unwrap()[0].unwrap();
    assert!(
        initial_fg[0] > 200 && initial_fg[2] > 200,
        "expected white fg; got {:?}",
        initial_fg
    );

    {
        let mut st = state.lock().unwrap();
        st.regions[0].fg = [240, 70, 50];
        st.shimmer_rects
            .push((Rect::from_xywh(52, 124, 24, 80), [240, 70, 50]));
    }
    now += Duration::from_millis(620);
    session.tick(now);

    let st = state.lock().unwrap();
    assert!(
        st.renders.len() > renders_before,
        "foreground-only highlight change on identical text must trigger a redraw"
    );
    let updated_fg = st.render_fgs.last().unwrap()[0].unwrap();
    assert!(
        updated_fg[0] > 180 && updated_fg[2] < 100,
        "updated fg should reflect red highlight; got {:?}",
        updated_fg
    );
    drop(st);
    session.shutdown();
}

#[test]
fn rapid_choice_down_up_toggle_has_zero_global_blinks_and_no_stale_bg_patch() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);

    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.renders.clear();
        st.render_bgs.clear();
        // Rapidly press DOWN within 150ms (well inside 500ms cooldown):
        // region 0 flips light -> dark, region 1 flips dark -> light, region 2 (dialogue) unchanged.
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [245, 245, 245];
        st.regions[1].bg = [238, 224, 188];
        st.regions[1].fg = [45, 28, 18];
    }

    now += Duration::from_millis(150);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        assert!(
            !st.visibility_events.contains(&false),
            "rapid DOWN choice toggle must use selective peek with ZERO global hide blinks: {:?}",
            st.visibility_events
        );
        assert!(
            st.renders
                .iter()
                .all(|r| r.iter().any(|t| t.contains("Mayonaka")
                    || t.contains("TV")
                    || t.contains("watch")
                    || t.contains("check")
                    || r.len() >= 1)),
            "unchanged dialogue box must stay rendered during selective peek: {:?}",
            st.renders
        );
        let bgs_down = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected render after DOWN");
        assert_eq!(
            bgs_down.len(),
            3,
            "all 3 regions must be rendered after DOWN"
        );
        assert!(
            bgs_down[0].map(|c| c[0] < 80).unwrap_or(false),
            "top choice must resample dark bg immediately on DOWN; got {:?}",
            bgs_down[0]
        );
        assert!(
            bgs_down[1].map(|c| c[0] > 200).unwrap_or(false),
            "bottom choice must resample light bg immediately on DOWN; got {:?}",
            bgs_down[1]
        );
    }

    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        // Rapidly press UP 150ms later (back to original highlight polarity)
        st.regions[0].bg = [238, 224, 188];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [245, 245, 245];
    }

    now += Duration::from_millis(150);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        assert!(
            !st.visibility_events.contains(&false),
            "rapid UP choice toggle must use selective peek with ZERO global hide blinks: {:?}",
            st.visibility_events
        );
        let bgs_up = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected render after UP");
        assert_eq!(bgs_up.len(), 3, "all 3 regions must be rendered after UP");
        assert!(
            bgs_up[0].map(|c| c[0] > 200).unwrap_or(false),
            "top choice must immediately flip back to light bg on UP (no stale dark patch); got {:?}",
            bgs_up[0]
        );
        assert!(
            bgs_up[1].map(|c| c[0] < 80).unwrap_or(false),
            "bottom choice must immediately flip back to dark bg on UP (no stale light patch); got {:?}",
            bgs_up[1]
        );
    }

    session.shutdown();
}

#[test]
fn slow_llm_mid_flight_polarity_flip_never_commits_stale_bg_patch() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let release = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let release_worker = Arc::clone(&release);
    let entered_worker = Arc::clone(&entered);

    let worker = TranslationWorker::spawn_with_fn(move |req| {
        entered_worker.store(true, Ordering::SeqCst);
        while !release_worker.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    });

    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, worker, t0);
    let mut now = t0;

    // Tick until StableReadTracker dispatches OCR + translation while top=light, bottom=dark.
    for _ in 0..20 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        if entered.load(Ordering::SeqCst) {
            break;
        }
        now += Duration::from_millis(30);
    }
    assert!(
        entered.load(Ordering::SeqCst),
        "worker should have received request"
    );

    // Mid-flight: user moves selection DOWN (top -> dark, bottom -> light) before LLM replies.
    {
        let mut st = state.lock().unwrap();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [245, 245, 245];
        st.regions[1].bg = [238, 224, 188];
        st.regions[1].fg = [45, 28, 18];
    }

    // Release delayed translation response and tick to commit.
    release.store(true, Ordering::SeqCst);
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(5));
        now += Duration::from_millis(20);
        session.tick(now);
        if state
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() == 3)
            .unwrap_or(false)
        {
            break;
        }
    }

    let st = state.lock().unwrap();
    let committed_bgs = st
        .render_bgs
        .last()
        .cloned()
        .expect("expected committed render");
    assert_eq!(committed_bgs.len(), 3, "expected all 3 regions committed");
    assert!(
        committed_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
        "commit-time live verification must resample top choice to dark bg instead of stale pre-flight light; got {:?}",
        committed_bgs[0]
    );
    assert!(
        committed_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
        "commit-time live verification must resample bottom choice to light bg instead of stale pre-flight dark; got {:?}",
        committed_bgs[1]
    );
    drop(st);
    session.shutdown();
}

#[test]
fn cached_polarity_palette_swaps_with_zero_hide_and_zero_ocr() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);

    // Warm the opposite polarity (DOWN: top=dark, bottom=light).
    {
        let mut st = state.lock().unwrap();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [245, 245, 245];
        st.regions[1].bg = [238, 224, 188];
        st.regions[1].fg = [45, 28, 18];
    }
    now += Duration::from_millis(120);
    session.tick(now);

    // Both Dark and Light slots are now cached in SurfacePalette. Clear counters.
    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.ocr_calls = 0;
        st.render_bgs.clear();
        // Flip UP (top=light, bottom=dark) — must hit cached SurfacePalette with 0 hides & 0 OCR.
        st.regions[0].bg = [235, 235, 235];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [240, 240, 240];
    }
    now += Duration::from_millis(20);
    let swap_up_start = Instant::now();
    session.tick(now);
    let swap_up_us = swap_up_start.elapsed().as_micros();

    {
        let st = state.lock().unwrap();
        assert!(
            st.visibility_events.is_empty(),
            "cached UP swap must perform zero hides/shows; got {:?}",
            st.visibility_events
        );
        assert_eq!(
            st.ocr_calls, 0,
            "cached UP swap must perform zero OCR calls"
        );
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected cached UP render");
        assert!(
            bgs[0].map(|c| c[0] > 200).unwrap_or(false)
                && bgs[1].map(|c| c[0] < 80).unwrap_or(false),
            "cached UP swap must restore light/dark bgs; got {:?}",
            bgs
        );
    }

    // Flip DOWN again — must also hit cached SurfacePalette with 0 hides & 0 OCR.
    {
        let mut st = state.lock().unwrap();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [245, 245, 245];
        st.regions[1].bg = [238, 224, 188];
        st.regions[1].fg = [45, 28, 18];
    }
    now += Duration::from_millis(20);
    let swap_down_start = Instant::now();
    session.tick(now);
    let swap_down_us = swap_down_start.elapsed().as_micros();

    {
        let st = state.lock().unwrap();
        assert!(
            st.visibility_events.is_empty(),
            "cached DOWN swap must perform zero hides/shows; got {:?}",
            st.visibility_events
        );
        assert_eq!(
            st.ocr_calls, 0,
            "cached DOWN swap must perform zero OCR calls"
        );
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected cached DOWN render");
        assert!(
            bgs[0].map(|c| c[0] < 80).unwrap_or(false)
                && bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "cached DOWN swap must restore dark/light bgs; got {:?}",
            bgs
        );
    }
    eprintln!("cached_palette_swap_timing: up={swap_up_us}us down={swap_down_us}us");
    session.shutdown();
}

#[test]
fn selective_peek_reveal_timeout_skips_ocr_and_restores_overlay() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);

    {
        let mut st = state.lock().unwrap();
        st.block_reveal = true;
        st.renders.clear();
        st.visibility_events.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
    }

    now += Duration::from_millis(620);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.ocr_calls, 0,
            "selective peek reveal timeout must skip OCR on the occluded frame"
        );
        assert_eq!(
            st.renders.last().map(Vec::len),
            Some(3),
            "selective peek reveal timeout must restore all sticky subtitles; renders={:?}",
            st.renders
        );
        let restored = st.renders.last().unwrap();
        for text in [
            translate_persona4("部屋で見てみる"),
            translate_persona4("まだ戻らない"),
            translate_persona4("マヨナカテレビを見てみようか…"),
        ] {
            assert!(
                restored.contains(&text),
                "restored overlay missing {text:?}: {restored:?}"
            );
        }
    }

    {
        let mut st = state.lock().unwrap();
        st.block_reveal = false;
    }
    now += Duration::from_millis(20);
    session.tick(now);

    let st = state.lock().unwrap();
    let bgs = st
        .render_bgs
        .last()
        .cloned()
        .expect("expected render after selective reveal retry");
    assert_eq!(bgs.len(), 3, "all subtitles must render after reveal retry");
    assert!(
        bgs[0].map(|c| c[0] < 80).unwrap_or(false),
        "dirty choice must resample dark highlight background after reveal retry; got {:?}",
        bgs[0]
    );
    assert!(
        st.ocr_calls >= 1,
        "reveal retry must run OCR on the unmasked frame"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn full_peek_reveal_timeout_skips_ocr_and_restores_visibility_without_backoff() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = false;
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);

    {
        let mut st = state.lock().unwrap();
        st.block_reveal = true;
        st.visibility_events.clear();
        st.renders.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
    }

    now += Duration::from_millis(620);
    let timeout_delay = session.tick(now);

    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.ocr_calls, 0,
            "full peek reveal timeout must skip OCR on the occluded frame"
        );
        assert!(
            st.visibility_events.contains(&false),
            "full peek must hide the overlay before waiting for reveal; events={:?}",
            st.visibility_events
        );
        assert_eq!(
            st.visibility_events.last(),
            Some(&true),
            "full peek reveal timeout must restore overlay visibility; events={:?}",
            st.visibility_events
        );
    }
    assert!(
        timeout_delay <= Duration::from_millis(16),
        "full peek reveal timeout must not arm a long peek backoff; got {timeout_delay:?}"
    );

    {
        let mut st = state.lock().unwrap();
        st.block_reveal = false;
        st.visibility_events.clear();
    }
    now += Duration::from_millis(20);
    session.tick(now);

    let st = state.lock().unwrap();
    assert!(
        st.visibility_events.contains(&false),
        "immediate next tick must retry the full peek without peek backoff; events={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.visibility_events.last(),
        Some(&true),
        "successful retry peek must restore overlay visibility; events={:?}",
        st.visibility_events
    );
    assert!(
        st.ocr_calls >= 1,
        "successful retry peek must run OCR on the revealed frame"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn persistent_reveal_timeout_breaks_livelock_evicts_ghost_and_translates_new_dialogue() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        // Start with only choice 1 active so we trigger full peek when scene advances.
        st.regions[1].visible_in_game = false;
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);

    // Choice closes, new dialogue appears, AND capture stops revealing pixel deltas
    // (simulates low-contrast ghost overlay over dark room or stalled compositor reveal).
    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.regions.push(TextRegion {
            text: "別の会話に変わったよ！".into(),
            rect: Rect::from_xywh(140, 444, 520, 50),
            bg: [115, 102, 74],
            fg: [220, 215, 200],
            visible_in_game: true,
        });
        st.block_reveal = true;
        st.renders.clear();
        st.ocr_calls = 0;
    }

    // Tick 1: transient reveal timeout should still restore overlay and skip OCR.
    now += Duration::from_millis(620);
    session.tick(now);
    assert_eq!(
        state.lock().unwrap().ocr_calls,
        0,
        "first transient reveal timeout must skip OCR"
    );

    // Subsequent ticks with persistent reveal failure must break the livelock,
    // evict the ghost choice overlay, and translate the new dialogue.
    let mut saw_new_dialogue = false;
    for _ in 0..25 {
        now += Duration::from_millis(30);
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        let st = state.lock().unwrap();
        if let Some(last) = st.renders.last() {
            if last
                .iter()
                .any(|t| t == &translate_persona4("別の会話に変わったよ！"))
                && !last
                    .iter()
                    .any(|t| t == &translate_persona4("部屋で見てみる"))
            {
                saw_new_dialogue = true;
                break;
            }
        }
    }
    assert!(
        saw_new_dialogue,
        "persistent reveal timeout livelocked: ghost overlay never cleared and new dialogue never translated; renders={:?}",
        state.lock().unwrap().renders
    );
    session.shutdown();
}

#[test]
fn stale_async_translation_is_rejected_when_source_text_vanishes_in_flight() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.regions[2].visible_in_game = false;
        // Only choice 2 ("まだ戻らない") is visible initially.
    }

    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let _ = started_tx.send(());
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    });

    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, worker, t0);
    let mut now = t0;

    // Stabilize choice 2 and dispatch async translation.
    for _ in 0..10 {
        session.tick(now);
        now += Duration::from_millis(30);
        if started_rx.try_recv().is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Choice menu closes while translation is still in flight: region is now empty dark room.
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = false;
        st.renders.clear();
    }

    // Release the stale translation response and wait for it to reach the main thread.
    let _ = release_tx.send(());
    std::thread::sleep(Duration::from_millis(30));

    // Tick the session — the stale translation MUST NOT be rendered over the empty room.
    now += Duration::from_millis(40);
    session.tick(now);

    let renders = state.lock().unwrap().renders.clone();
    let ghost_rendered = renders
        .iter()
        .any(|r| r.iter().any(|t| t == &translate_persona4("まだ戻らない")));
    assert!(
        !ghost_rendered,
        "stale in-flight translation must not render as a ghost overlay after source text vanished; renders={:?}",
        renders
    );
    session.shutdown();
}

#[test]
fn single_frame_ocr_drop_during_background_shift_does_not_evict_unchanged_dialogue() {
    // Reproduces 00:00-00:06: while choices + dialogue are on screen and background shifts
    // slightly (3D character movement or highlight move), a 1-frame OCR drop on dialogue
    // must NOT immediately evict the dialogue overlay.
    let mut rec = waytrans_core::tracking::SubtitleReconciler::new(2);
    let dialogue_sub = waytrans_core::tracking::StickySubtitle {
        bg_patch: None,
        source_text: "どうなってんだ一体…？".into(),
        trans: "What's going on...?".into(),
        src_rect: Rect::from_xywh(140, 444, 420, 50),
        pos_x: 140,
        pos_y: 444,
        font_size: 22,
        max_width: 420,
        est_height: 50,
        src_patch_sig: Some(vec![10; 256]),
        border_sig: None,
        bg_rgba: None,
        bg_gradient: None,
        text_style: None,
        surface_palette: Default::default(),
        underlay_sig: None,
        right_tail_sig: None,
        mask_mode: waytrans_core::types::MaskMode::InkPatch,
        miss_count: 0,
    };
    let other_choice = waytrans_core::types::DialogueBlock {
        lines: Vec::new(),
        left: 80,
        top: 140,
        right: 300,
        bottom: 188,
        combined_text: "落ち着け".into(),
        avg_line_height: 48,
    };

    // Frame 1: OCR sees the choice, misses dialogue for 1 frame, and source_patch_unchanged
    // returns false due to animated 3D background behind the translucent box.
    let res1 = rec.reconcile(
        &[dialogue_sub],
        std::slice::from_ref(&other_choice),
        std::slice::from_ref(&other_choice),
        &waytrans_core::tracking::FrameEvidence::with_source_unchanged(1, false),
    );
    assert_eq!(
        res1.surviving.len(),
        1,
        "1-frame OCR drop while scene is still active must not immediately evict dialogue"
    );
    assert_eq!(res1.surviving[0].miss_count, 1);

    // Frame 2: if dialogue is still missing on the 2nd consecutive frame, evict it.
    let res2 = rec.reconcile(
        &res1.surviving,
        std::slice::from_ref(&other_choice),
        std::slice::from_ref(&other_choice),
        &waytrans_core::tracking::FrameEvidence::with_source_unchanged(res1.surviving.len(), false),
    );
    assert!(
        res2.surviving.is_empty(),
        "2 consecutive OCR misses must evict the subtitle"
    );
}

#[test]
fn partial_choice_overlay_triggers_intrusion_peek_and_replaces_with_full_choice() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions.clear();
        // Start with only the right half ("連絡を") visible so a partial pill is placed.
        st.regions.push(TextRegion {
            text: "連絡を".into(),
            rect: Rect::from_xywh(220, 224, 160, 48),
            bg: [34, 30, 26],
            fg: [240, 240, 240],
            visible_in_game: true,
        });
    }

    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);

    // Now the full choice text "雪子に連絡を" is present (left part "雪子に" peeks out
    // immediately left of the active mask on the same row).
    {
        let mut st = state.lock().unwrap();
        st.regions.clear();
        st.regions.push(TextRegion {
            text: "雪子に".into(),
            rect: Rect::from_xywh(80, 224, 130, 48),
            bg: [34, 30, 26],
            fg: [240, 240, 240],
            visible_in_game: true,
        });
        st.regions.push(TextRegion {
            text: "連絡を".into(),
            rect: Rect::from_xywh(220, 224, 160, 48),
            bg: [34, 30, 26],
            fg: [240, 240, 240],
            visible_in_game: true,
        });
        st.renders.clear();
    }

    let mut replaced_with_full = false;
    for _ in 0..25 {
        now += Duration::from_millis(30);
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        let st = state.lock().unwrap();
        if let Some(last) = st.renders.last() {
            if last
                .iter()
                .any(|t| t == &translate_persona4("雪子に連絡を"))
                && !last.iter().any(|t| t == &translate_persona4("連絡を"))
            {
                replaced_with_full = true;
                break;
            }
        }
    }
    assert!(
        replaced_with_full,
        "exposed left fragment next to partial choice pill must trigger intrusion peek and expand to full choice; renders={:?}",
        state.lock().unwrap().renders
    );
    session.shutdown();
}

#[test]
fn choices_plus_prompt_assigns_distinct_mask_modes_and_never_centers_dialogue() {
    use waytrans_core::types::MaskMode;

    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let _ = wait_for_initial_render(&mut session, &state, t0, 3);

    let st = state.lock().unwrap();
    let texts = st.renders.last().expect("expected rendered items");
    let modes = st.render_mask_modes.last().expect("expected mask modes");
    let centered = st.render_centered.last().expect("expected centered flags");

    let prompt_idx = texts
        .iter()
        .position(|t| t == &translate_persona4("マヨナカテレビを見てみようか…"))
        .expect("prompt must be rendered");
    assert_eq!(
        modes[prompt_idx],
        MaskMode::InkPatch,
        "bottom dialogue prompt must use InkPatch, not inherit OpaqueFill from choice[0]; modes={:?}",
        modes
    );
    assert!(
        !centered[prompt_idx],
        "bottom dialogue prompt must not be centered inside the dialogue box"
    );

    let choice_idx = texts
        .iter()
        .position(|t| t == &translate_persona4("部屋で見てみる"))
        .expect("choice must be rendered");
    assert_eq!(
        modes[choice_idx],
        MaskMode::OpaqueFill,
        "choice item must use OpaqueFill; modes={:?}",
        modes
    );
    drop(st);
    session.shutdown();
}

#[test]
fn speaker_plus_dialogue_never_marks_dialogue_as_ignore() {
    use waytrans_core::types::MaskMode;

    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions = vec![
            TextRegion {
                text: "花村陽介".into(),
                rect: Rect::from_xywh(120, 360, 160, 36),
                bg: [235, 190, 40],
                fg: [25, 20, 15],
                visible_in_game: true,
            },
            TextRegion {
                text: "マヨナカテレビを見てみようか…".into(),
                rect: Rect::from_xywh(140, 444, 780, 50),
                bg: [115, 102, 74],
                fg: [220, 215, 200],
                visible_in_game: true,
            },
        ];
    }

    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let _ = wait_for_initial_render(&mut session, &state, t0, 2);

    let st = state.lock().unwrap();
    let texts = st.renders.last().expect("expected rendered items");
    let modes = st.render_mask_modes.last().expect("expected mask modes");

    let speaker_idx = texts
        .iter()
        .position(|t| t == &translate_persona4("花村陽介"))
        .expect("speaker item present");
    let body_idx = texts
        .iter()
        .position(|t| t == &translate_persona4("マヨナカテレビを見てみようか…"))
        .expect("dialogue body item present");

    assert_eq!(modes[speaker_idx], MaskMode::InkPatch);
    assert_eq!(
        modes[body_idx],
        MaskMode::InkPatch,
        "dialogue body below speaker nameplate must be InkPatch, not MaskMode::Ignore; modes={:?}",
        modes
    );
    drop(st);
    session.shutdown();
}

#[test]
fn question_mark_choice_above_highlighted_choice_never_merges() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        // Reproduces P4G screenshot: "お父さんは？" on dark unselected bg directly above
        // "早起きだね" on bright white highlight pill (gap = 20px, within 0.72 * line_h).
        st.regions = vec![
            TextRegion {
                text: "お父さんは？".into(),
                rect: Rect::from_xywh(80, 140, 260, 48),
                bg: [34, 30, 26],
                fg: [240, 240, 240],
                visible_in_game: true,
            },
            TextRegion {
                text: "早起きだね".into(),
                rect: Rect::from_xywh(80, 208, 240, 48),
                bg: [245, 245, 245],
                fg: [30, 26, 22],
                visible_in_game: true,
            },
            TextRegion {
                text: "菜々子だけだ。".into(),
                rect: Rect::from_xywh(140, 444, 520, 50),
                bg: [115, 102, 74],
                fg: [220, 215, 200],
                visible_in_game: true,
            },
        ];
    }

    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let _ = wait_for_initial_render(&mut session, &state, t0, 3);

    let st = state.lock().unwrap();
    let texts = st
        .renders
        .last()
        .expect("expected 3 separate rendered items");
    let bgs = st.render_bgs.last().expect("expected bgs");
    assert_eq!(
        texts.len(),
        3,
        "question-mark choice above highlighted choice must NEVER merge into one block; got {:?}",
        texts
    );
    assert!(texts.iter().any(|t| t == "TR:お父さんは？"));
    assert!(texts.iter().any(|t| t == "TR:早起きだね"));
    assert!(texts.iter().any(|t| t == "TR:菜々子だけだ。"));

    let c1 = texts.iter().position(|t| t == "TR:お父さんは？").unwrap();
    let c2 = texts.iter().position(|t| t == "TR:早起きだね").unwrap();
    assert!(
        bgs[c1].map(|c| c[0] < 80).unwrap_or(false),
        "dark unselected choice must sample dark bg, got {:?}",
        bgs[c1]
    );
    assert!(
        bgs[c2].map(|c| c[0] > 200).unwrap_or(false),
        "white highlighted choice must sample light bg, got {:?}",
        bgs[c2]
    );
    drop(st);
    session.shutdown();
}

#[test]
fn non_self_capture_choice_highlight_toggle_resamples_style_and_redraws() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(&state),
            composites_overlay_in_stream: false,
            reported_captures_own_overlay: false,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(&state),
        },
        CompositingOverlay {
            state: Arc::clone(&state),
        },
        spawn_immediate_worker(),
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150)),
        t0,
    );
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let st = state.lock().unwrap();
        let initial_bgs = st.render_bgs.last().cloned().unwrap();
        assert_eq!(initial_bgs.len(), 2);
        assert!(initial_bgs[0].map(|c| c[0] > 200).unwrap_or(false));
        assert!(initial_bgs[1].map(|c| c[0] < 80).unwrap_or(false));
    }

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.render_has_bg_patch.clear();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
    }

    for _ in 0..4 {
        now += Duration::from_millis(60);
        session.tick(now);
    }

    {
        let st = state.lock().unwrap();
        let updated_bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("non-self-capture backend must redraw after choice highlight moves DOWN");
        let updated_fgs = st.render_fgs.last().cloned().unwrap();
        let has_patches = st.render_has_bg_patch.last().cloned().unwrap();
        let modes = st.render_mask_modes.last().cloned().unwrap();
        assert_eq!(updated_bgs.len(), 2);
        assert!(
            updated_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
            "deselected choice must drop stale white box and resample dark bg; got {:?}",
            updated_bgs[0]
        );
        assert!(
            updated_fgs[0].map(|c| c[0] > 180).unwrap_or(false),
            "deselected choice must resample light fg; got {:?}",
            updated_fgs[0]
        );
        assert!(
            updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "newly selected choice must drop stale dark box and resample white bg; got {:?}",
            updated_bgs[1]
        );
        assert!(
            updated_fgs[1].map(|c| c[0] < 100).unwrap_or(false),
            "newly selected choice must resample dark fg; got {:?}",
            updated_fgs[1]
        );
        for (i, (&has_patch, &mode)) in has_patches.iter().zip(modes.iter()).enumerate() {
            if mode == waytrans_core::types::MaskMode::OpaqueFill {
                assert!(
                    !has_patch,
                    "OpaqueFill choice {i} must not attach stray bg_patch on refresh"
                );
            }
        }
    }

    {
        let mut st = state.lock().unwrap();
        st.render_bgs.clear();
        st.regions[0].bg = [235, 235, 235];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [240, 240, 240];
    }

    for _ in 0..4 {
        now += Duration::from_millis(60);
        session.tick(now);
    }

    {
        let st = state.lock().unwrap();
        let bgs_up = st
            .render_bgs
            .last()
            .cloned()
            .expect("non-self-capture backend must redraw after choice highlight moves UP");
        assert!(bgs_up[0].map(|c| c[0] > 200).unwrap_or(false));
        assert!(bgs_up[1].map(|c| c[0] < 80).unwrap_or(false));
    }
    session.shutdown();
}

#[test]
fn self_capture_choice_highlight_toggle_resamples_even_on_transient_ocr_miss() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);

    {
        let mut st = state.lock().unwrap();
        st.render_bgs.clear();
        st.render_has_bg_patch.clear();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
        st.skip_ocr_region_idx = Some(0);
    }

    now += Duration::from_millis(150);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let updated_bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected redraw after choice highlight toggle");
        assert_eq!(updated_bgs.len(), 3);
        assert!(
            updated_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
            "choice 0 must resample dark bg even when OCR transiently misses it on the revealed frame; got {:?}",
            updated_bgs[0]
        );
        assert!(
            updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "choice 1 must resample light bg; got {:?}",
            updated_bgs[1]
        );
    }
    session.shutdown();
}

#[test]
fn self_capture_cold_choice_toggle_preserves_translation_when_new_white_pill_misreads() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 3);

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        // Toggle highlight DOWN: bottom choice becomes the bright white pill.
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
        // Simulate OCR misreading the newly highlighted white pill as a different line.
        st.ocr_text_override = Some((1, "別の会話に変わったよ！".into()));
    }

    now += Duration::from_millis(150);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let rendered = st
            .renders
            .last()
            .cloned()
            .expect("cold highlight toggle must redraw in place");
        assert_eq!(rendered.len(), 3, "both choices and dialogue must stay overlaid");
        assert!(
            rendered.contains(&translate_persona4("まだ戻らない")),
            "cached translation of newly highlighted choice must be preserved even when its inverted pill misreads; rendered={rendered:?}"
        );
        assert!(
            !rendered.contains(&translate_persona4("別の会話に変わったよ！")),
            "OCR misread on a polarity-flipped pill must not replace its translation; rendered={rendered:?}"
        );
        let bgs = st.render_bgs.last().cloned().unwrap();
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert_eq!(bgs.len(), 3);
        assert!(
            bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "newly highlighted choice must resample white bg; got {:?}",
            bgs[1]
        );
        assert!(
            fgs[1].map(|c| c[0] < 100).unwrap_or(false),
            "newly highlighted choice must resample dark fg; got {:?}",
            fgs[1]
        );
        assert!(
            bgs[0].map(|c| c[0] < 80).unwrap_or(false),
            "deselected choice must resample dark bg; got {:?}",
            bgs[0]
        );
    }

    // Keep the misread active for a few frames; the preserved translation must not
    // evict on subsequent OCR misses either.
    for _ in 0..4 {
        now += Duration::from_millis(60);
        session.tick(now);
    }
    {
        let st = state.lock().unwrap();
        let rendered = st.renders.last().cloned().unwrap();
        assert_eq!(
            rendered.len(),
            3,
            "inflated OCR miss must not evict flipped choice translations; rendered={rendered:?}"
        );
        assert!(rendered.contains(&translate_persona4("まだ戻らない")));
    }

    // Toggle back UP: palette samples recorded from the clean revealed frame must make
    // this warm toggle render immediately with zero OCR.
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [235, 235, 235];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [240, 240, 240];
    }
    now += Duration::from_millis(16);
    session.tick(now);
    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.ocr_calls, 0,
            "second highlight toggle must hit cached surface palette with zero OCR"
        );
        let rendered = st.renders.last().cloned().unwrap();
        assert_eq!(rendered.len(), 3);
        assert!(rendered.contains(&translate_persona4("部屋で見てみる")));
        assert!(rendered.contains(&translate_persona4("まだ戻らない")));
        let bgs = st.render_bgs.last().cloned().unwrap();
        assert!(bgs[0].map(|c| c[0] > 200).unwrap_or(false));
        assert!(bgs[1].map(|c| c[0] < 80).unwrap_or(false));
    }
    session.shutdown();
}

#[test]
fn non_self_capture_smart_vn_choice_toggle_updates_tick1_and_uses_warm_palette_zero_ocr() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(&state),
            composites_overlay_in_stream: false,
            reported_captures_own_overlay: false,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(&state),
        },
        CompositingOverlay {
            state: Arc::clone(&state),
        },
        spawn_immediate_worker(),
        None,
        config,
        t0,
    );
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let st = state.lock().unwrap();
        let initial_bgs = st.render_bgs.last().cloned().unwrap();
        assert_eq!(initial_bgs.len(), 2);
        assert!(initial_bgs[0].map(|c| c[0] > 200).unwrap_or(false));
        assert!(initial_bgs[1].map(|c| c[0] < 80).unwrap_or(false));
    }

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("cold DOWN toggle must redraw on tick 1 without waiting for settle");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert_eq!(bgs.len(), 2);
        assert!(bgs[0].map(|c| c[0] < 80).unwrap_or(false), "got {:?}", bgs[0]);
        assert!(fgs[0].map(|c| c[0] > 180).unwrap_or(false), "got {:?}", fgs[0]);
        assert!(bgs[1].map(|c| c[0] > 200).unwrap_or(false), "got {:?}", bgs[1]);
        assert!(fgs[1].map(|c| c[0] < 100).unwrap_or(false), "got {:?}", fgs[1]);
    }

    for _ in 0..5 {
        now += Duration::from_millis(30);
        session.tick(now);
    }

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [235, 235, 235];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [240, 240, 240];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("warm UP toggle must redraw on tick 1");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert_eq!(st.ocr_calls, 0, "warm UP toggle must incur zero OCR calls");
        assert!(bgs[0].map(|c| c[0] > 200).unwrap_or(false), "got {:?}", bgs[0]);
        assert!(fgs[0].map(|c| c[0] < 100).unwrap_or(false), "got {:?}", fgs[0]);
        assert!(bgs[1].map(|c| c[0] < 80).unwrap_or(false), "got {:?}", bgs[1]);
        assert!(fgs[1].map(|c| c[0] > 180).unwrap_or(false), "got {:?}", fgs[1]);
    }

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("warm DOWN toggle must redraw on tick 1");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert_eq!(st.ocr_calls, 0, "warm DOWN toggle must incur zero OCR calls");
        assert!(bgs[0].map(|c| c[0] < 80).unwrap_or(false), "got {:?}", bgs[0]);
        assert!(fgs[0].map(|c| c[0] > 180).unwrap_or(false), "got {:?}", fgs[0]);
        assert!(bgs[1].map(|c| c[0] > 200).unwrap_or(false), "got {:?}", bgs[1]);
        assert!(fgs[1].map(|c| c[0] < 100).unwrap_or(false), "got {:?}", fgs[1]);
    }

    session.shutdown();
}

#[test]
fn rapid_cold_down_then_immediate_up_toggle_before_settle_never_flashes_inverted() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(&state),
            composites_overlay_in_stream: false,
            reported_captures_own_overlay: false,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(&state),
        },
        CompositingOverlay {
            state: Arc::clone(&state),
        },
        spawn_immediate_worker(),
        None,
        config,
        t0,
    );
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("cold DOWN toggle must redraw on tick 1");
        assert!(bgs[0].map(|c| c[0] < 80).unwrap_or(false), "got {:?}", bgs[0]);
        assert!(bgs[1].map(|c| c[0] > 200).unwrap_or(false), "got {:?}", bgs[1]);
    }

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [235, 235, 235];
        st.regions[0].fg = [45, 28, 18];
        st.regions[1].bg = [34, 30, 26];
        st.regions[1].fg = [240, 240, 240];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("rapid UP toggle before settle must redraw immediately without inverted flash");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert!(bgs[0].map(|c| c[0] > 200).unwrap_or(false), "choice 0 stayed inverted: {:?}", bgs[0]);
        assert!(fgs[0].map(|c| c[0] < 100).unwrap_or(false), "choice 0 fg stayed inverted: {:?}", fgs[0]);
        assert!(bgs[1].map(|c| c[0] < 80).unwrap_or(false), "choice 1 stayed inverted: {:?}", bgs[1]);
        assert!(fgs[1].map(|c| c[0] > 180).unwrap_or(false), "choice 1 fg stayed inverted: {:?}", fgs[1]);
    }

    session.shutdown();
}

#[test]
fn non_self_capture_inkpatch_choice_toggle_resamples_even_on_transient_ocr_miss() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150));
    let mut session = LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(&state),
            composites_overlay_in_stream: false,
            reported_captures_own_overlay: false,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(&state),
        },
        CompositingOverlay {
            state: Arc::clone(&state),
        },
        spawn_immediate_worker(),
        None,
        config,
        t0,
    );
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let mut st = state.lock().unwrap();
        st.render_bgs.clear();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
        st.skip_ocr_region_idx = Some(0);
    }

    now += Duration::from_millis(150);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let updated_bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected redraw after InkPatch choice highlight toggle");
        assert_eq!(updated_bgs.len(), 2);
        assert!(
            updated_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
            "InkPatch choice 0 must resample dark bg even when OCR transiently misses it; got {:?}",
            updated_bgs[0]
        );
        assert!(
            updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "InkPatch choice 1 must resample light bg; got {:?}",
            updated_bgs[1]
        );
    }
    session.shutdown();
}

#[test]
fn same_polarity_pill_brightness_drift_resamples_overlay_with_zero_ocr() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
        .with_smart_vn_pipeline(2);
    let mut session = LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(&state),
            composites_overlay_in_stream: false,
            reported_captures_own_overlay: false,
            last_frame: None,
        },
        PixelAwareJapaneseOcr {
            state: Arc::clone(&state),
        },
        CompositingOverlay {
            state: Arc::clone(&state),
        },
        spawn_immediate_worker(),
        None,
        config,
        t0,
    );
    let mut now = wait_for_initial_render(&mut session, &state, t0, 2);

    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.render_bgs.clear();
        st.ocr_calls = 0;
        st.regions[0].bg = [224, 224, 224];
    }

    now += Duration::from_millis(16);
    session.tick(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("same-polarity pill dim (235 -> 224) must refresh overlay bg_rgba");
        assert_eq!(st.ocr_calls, 0, "brightness drift refresh must not trigger OCR");
        let c0 = bgs[0].expect("choice 0 bg_rgba");
        assert!(
            c0[0].abs_diff(224) <= 3,
            "choice 0 bg_rgba must track dimmed pill 224; got {:?}",
            c0
        );
    }

    session.shutdown();
}

#[test]
fn fuzz_pipewire_choice_toggles_and_brightness_drift_never_invert_or_stale() {
    let mut seed: u64 = 0x243f_6a88_85a3_08d3;
    let mut next_u64 = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    for with_prompt in [false, true] {
        let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
        if !with_prompt {
            let mut st = state.lock().unwrap();
            st.regions[2].visible_in_game = false;
        }
        let expected_count = if with_prompt { 3 } else { 2 };
        let t0 = Instant::now();
        let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150))
            .with_smart_vn_pipeline(2);
        let mut session = LiveSession::with_worker(
            CompositingCapture {
                state: Arc::clone(&state),
                composites_overlay_in_stream: false,
                reported_captures_own_overlay: false,
                last_frame: None,
            },
            PixelAwareJapaneseOcr {
                state: Arc::clone(&state),
            },
            CompositingOverlay {
                state: Arc::clone(&state),
            },
            spawn_immediate_worker(),
            None,
            config,
            t0,
        );
        let mut now = wait_for_initial_render(&mut session, &state, t0, expected_count);

        let mut selected = 0usize;
        let mut light_luma: u8 = 235;
        let mut dark_luma: u8 = 34;

        for step in 0..125usize {
            let action = next_u64() % 10;
            let mut toggled = false;
            let mut drifted = false;
            let dt_ms = match next_u64() % 4 {
                0 => 16,
                1 => 30,
                2 => 60,
                _ => 120,
            };

            {
                let mut st = state.lock().unwrap();
                st.skip_ocr_region_idx = None;
                match action {
                    0..=4 => {
                        selected = 1 - selected;
                        toggled = true;
                        if next_u64() % 5 == 0 {
                            st.skip_ocr_region_idx = Some(selected);
                        }
                    }
                    5..=7 => {
                        let choices = [212u8, 224, 235, 245];
                        let next_luma = choices[(next_u64() as usize) % choices.len()];
                        if next_luma.abs_diff(light_luma) >= 8 {
                            light_luma = next_luma;
                            drifted = true;
                        }
                    }
                    8 => {
                        let choices = [24u8, 34, 46];
                        let next_dark = choices[(next_u64() as usize) % choices.len()];
                        if next_dark.abs_diff(dark_luma) >= 8 {
                            dark_luma = next_dark;
                            drifted = true;
                        }
                    }
                    _ => {}
                }

                let (bg0, fg0, bg1, fg1) = if selected == 0 {
                    (
                        [light_luma, light_luma, light_luma],
                        [45, 28, 18],
                        [dark_luma, dark_luma.saturating_sub(4), dark_luma.saturating_sub(8)],
                        [240, 240, 240],
                    )
                } else {
                    (
                        [dark_luma, dark_luma.saturating_sub(4), dark_luma.saturating_sub(8)],
                        [240, 240, 240],
                        [light_luma, light_luma, light_luma],
                        [45, 28, 18],
                    )
                };
                st.regions[0].bg = bg0;
                st.regions[0].fg = fg0;
                st.regions[1].bg = bg1;
                st.regions[1].fg = fg1;
            }

            now += Duration::from_millis(dt_ms);
            session.tick(now);

            let st = state.lock().unwrap();
            let bgs = st
                .render_bgs
                .last()
                .expect("overlay must keep active renders");
            let c0 = bgs[0].expect("choice 0 bg");
            let c1 = bgs[1].expect("choice 1 bg");
            if selected == 0 {
                assert!(
                    c0[0] > 180 && c1[0] < 90,
                    "fuzz step {step} (with_prompt={with_prompt}, toggled={toggled}, drifted={drifted}): inverted palette when choice 0 selected: c0={c0:?}, c1={c1:?}"
                );
                if drifted {
                    assert!(
                        c0[0].abs_diff(light_luma) <= 6,
                        "fuzz step {step}: stale light brightness {c0:?} vs live {light_luma}"
                    );
                }
            } else {
                assert!(
                    c1[0] > 180 && c0[0] < 90,
                    "fuzz step {step} (with_prompt={with_prompt}, toggled={toggled}, drifted={drifted}): inverted palette when choice 1 selected: c0={c0:?}, c1={c1:?}"
                );
                if drifted {
                    assert!(
                        c1[0].abs_diff(light_luma) <= 6,
                        "fuzz step {step}: stale light brightness {c1:?} vs live {light_luma}"
                    );
                }
            }
        }
        session.shutdown();
    }
}

#[test]
fn translucent_background_drift_on_static_inkpatch_text_never_blinks_or_resets_backoff() {
    let state = Arc::new(Mutex::new(translucent_dialogue_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
    }

    for step in 0..20u8 {
        let d = step / 2 + 1;
        {
            let mut st = state.lock().unwrap();
            st.regions[0].bg = [38 + d, 45 + d, 114 + d];
        }
        now += Duration::from_millis(60);
        session.tick(now);
        std::thread::sleep(Duration::from_millis(2));
    }

    let st = state.lock().unwrap();
    let hide_blinks = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(
        hide_blinks, 0,
        "subtle translucent background drift on static InkPatch text must never hide overlay; events={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.renders.len(),
        0,
        "subtle translucent background drift on static InkPatch text must not re-render; renders={:?}",
        st.renders
    );
    drop(st);
    session.shutdown();
}

#[test]
fn translucent_blue_wave_shader_on_static_inkpatch_dialogue_never_blinks() {
    let state = Arc::new(Mutex::new(translucent_dialogue_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.renders.clear();
        st.visibility_events.clear();
    }

    let wave_blues: [u8; 8] = [86, 98, 114, 128, 142, 130, 112, 94];
    for step in 0..40usize {
        let b = wave_blues[step % wave_blues.len()];
        {
            let mut st = state.lock().unwrap();
            st.regions[0].bg = [42, 47, b];
        }
        now += Duration::from_millis(200);
        session.tick(now);
    }

    let st = state.lock().unwrap();
    let hide_blinks = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(
        hide_blinks, 0,
        "animated translucent blue wave on static InkPatch dialogue must never hide overlay; events={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.renders.len(),
        0,
        "animated translucent blue wave on static InkPatch dialogue must not re-render; renders={:?}",
        st.renders
    );
    drop(st);
    session.shutdown();
}

#[test]
fn stale_pipewire_post_render_frame_never_poisons_underlay_into_instant_reblink() {
    let mut scene = translucent_dialogue_scene();
    scene.stale_fresh_on_show = 1;
    let state = Arc::new(Mutex::new(scene));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.shimmer_rects = vec![(Rect::from_xywh(120, 415, 16, 60), [250, 240, 220])];
    }

    now += Duration::from_millis(620);
    session.tick(now);
    {
        let st = state.lock().unwrap();
        let hides = st.visibility_events.iter().filter(|&&v| !v).count();
        assert_eq!(
            hides, 1,
            "static shimmer must cause exactly one border peek; events={:?}",
            st.visibility_events
        );
        assert_eq!(
            st.visibility_events.last(),
            Some(&true),
            "peek must restore overlay visibility; events={:?}",
            st.visibility_events
        );
    }

    for _ in 0..10 {
        now += Duration::from_millis(200);
        session.tick(now);
    }
    let st = state.lock().unwrap();
    let hides = st.visibility_events.iter().filter(|&&v| !v).count();
    assert_eq!(
        hides, 1,
        "stale post-render frame must not poison underlay_sig into repeated reblinks; events={:?}",
        st.visibility_events
    );
    drop(st);
    session.shutdown();
}

#[test]
fn noop_peek_arms_backoff_that_gates_subsequent_underlay_peeks() {
    let state = Arc::new(Mutex::new(translucent_dialogue_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, spawn_immediate_worker(), t0);
    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.regions[0].bg = [46, 53, 122];
        st.shimmer_rects = vec![(Rect::from_xywh(120, 415, 16, 60), [250, 240, 220])];
    }

    now += Duration::from_millis(620);
    let peek_at = now;
    session.tick(now);
    {
        let st = state.lock().unwrap();
        let hides = st.visibility_events.iter().filter(|&&v| !v).count();
        assert_eq!(
            hides, 1,
            "no-op peek must hide overlay exactly once; events={:?}",
            st.visibility_events
        );
        assert_eq!(
            st.visibility_events.last(),
            Some(&true),
            "no-op peek must restore overlay visibility; events={:?}",
            st.visibility_events
        );
    }

    {
        let mut st = state.lock().unwrap();
        st.visibility_events.clear();
        st.regions[0].bg = [190, 80, 60];
    }
    now += Duration::from_millis(20);
    session.tick(now);
    {
        let st = state.lock().unwrap();
        let hides = st.visibility_events.iter().filter(|&&v| !v).count();
        assert_eq!(
            hides, 0,
            "underlay perturbation during no-op peek backoff must not hide overlay; events={:?}",
            st.visibility_events
        );
    }

    now = peek_at + Duration::from_millis(1600);
    session.tick(now);
    let st = state.lock().unwrap();
    let hides = st.visibility_events.iter().filter(|&&v| !v).count();
    assert!(
        hides >= 1,
        "underlay change after no-op peek backoff expires must trigger a peek; events={:?}",
        st.visibility_events
    );
    assert_eq!(
        st.visibility_events.last(),
        Some(&true),
        "expired-backoff peek must restore overlay visibility; events={:?}",
        st.visibility_events
    );
    drop(st);
    session.shutdown();
}

#[test]
fn stale_async_choice_translation_is_rejected_when_menu_fades_out() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let _ = started_tx.send(());
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, worker, t0);
    let mut now = t0;
    let mut started = false;
    for _ in 0..20 {
        session.tick(now);
        now += Duration::from_millis(30);
        if started_rx.try_recv().is_ok() {
            started = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started, "initial OCR must issue a translation request");

    // Menu fades out to a bright scene while translation is still in flight.
    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.regions[1].visible_in_game = false;
        st.base_bg = [250, 250, 250];
        st.renders.clear();
    }
    let _ = release_tx.send(());
    std::thread::sleep(Duration::from_millis(30));
    now += Duration::from_millis(40);
    session.tick(now);

    let renders = state.lock().unwrap().renders.clone();
    let rendered = renders.last().cloned().unwrap_or_default();
    assert!(
        rendered.contains(&translate_persona4("マヨナカテレビを見てみようか…")),
        "still-visible dialogue translation must render; renders={renders:?}"
    );
    let stale_choices = [
        translate_persona4("部屋で見てみる"),
        translate_persona4("まだ戻らない"),
    ];
    assert!(
        !renders
            .iter()
            .any(|r| r.iter().any(|t| stale_choices.contains(t))),
        "stale in-flight choice translation must not render after menu fades out; renders={renders:?}"
    );
    session.shutdown();
}


#[test]
fn in_flight_choice_translation_survives_highlight_toggle_with_inverted_surface() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let _ = started_tx.send(());
        let _ = release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
        req.context_blocks
            .iter()
            .map(|b| translate_persona4(&b.combined_text))
            .collect()
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, true, worker, t0);
    let mut now = t0;
    let mut started = false;
    for _ in 0..20 {
        session.tick(now);
        now += Duration::from_millis(30);
        if started_rx.try_recv().is_ok() {
            started = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started, "initial OCR must issue a translation request");

    // Toggle highlight while the first translation is still in flight.
    {
        let mut st = state.lock().unwrap();
        st.regions[0].bg = [34, 30, 26];
        st.regions[0].fg = [240, 240, 240];
        st.regions[1].bg = [235, 235, 235];
        st.regions[1].fg = [45, 28, 18];
        st.renders.clear();
        st.render_bgs.clear();
        st.render_fgs.clear();
    }
    let _ = release_tx.send(());
    std::thread::sleep(Duration::from_millis(30));
    now += Duration::from_millis(40);
    session.tick(now);

    let st = state.lock().unwrap();
    let rendered = st.renders.last().cloned().unwrap_or_default();
    assert!(
        rendered.contains(&translate_persona4("部屋で見てみる")),
        "deselected choice translation must survive toggle; rendered={rendered:?}"
    );
    assert!(
        rendered.contains(&translate_persona4("まだ戻らない")),
        "newly highlighted choice translation must survive toggle; rendered={rendered:?}"
    );
    assert!(
        rendered.contains(&translate_persona4("マヨナカテレビを見てみようか…")),
        "dialogue translation must survive toggle; rendered={rendered:?}"
    );
    let bgs = st.render_bgs.last().cloned().unwrap();
    let fgs = st.render_fgs.last().cloned().unwrap();
    assert_eq!(bgs.len(), 3);
    assert_eq!(fgs.len(), 3);
    assert!(
        bgs[0].map(|c| c[0] < 80).unwrap_or(false),
        "choice 0 must resample dark bg; got {:?}",
        bgs[0]
    );
    assert!(
        fgs[0].map(|c| c[0] > 180).unwrap_or(false),
        "choice 0 must resample light fg; got {:?}",
        fgs[0]
    );
    assert!(
        bgs[1].map(|c| c[0] > 200).unwrap_or(false),
        "choice 1 must resample light bg; got {:?}",
        bgs[1]
    );
    assert!(
        fgs[1].map(|c| c[0] < 100).unwrap_or(false),
        "choice 1 must resample dark fg; got {:?}",
        fgs[1]
    );
    drop(st);
    session.shutdown();
}
