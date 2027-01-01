use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
use waytrans_core::runtime::{LiveSession, LiveSessionConfig, TranslationOutput, TranslationWorker};
use waytrans_core::scene::{ObservedBlock, PresentationStyle};
use waytrans_core::types::{
    CaptureTrust, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrEngine, OcrLine, OverlayPresenter,
    Rect, RenderPlan, Result, ScreenCapture,
};
use waytrans_core::vn_layout::BlockRole;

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
    previous_visible: bool,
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
            previous_visible: true,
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

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }
}

struct CompositingOverlay {
    state: Arc<Mutex<CompositorState>>,
}

impl OverlayPresenter for CompositingOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        if plan.visible && !st.overlay_visible && st.stale_fresh_on_show > 0 {
            st.pending_stale_fresh = true;
            st.stale_fresh_on_show -= 1;
        }
        if plan.visible != st.previous_visible {
            st.previous_visible = plan.visible;
            st.visibility_events.push(plan.visible);
        }
        st.overlay_visible = plan.visible;
        let items = &plan.items;
        let texts: Vec<String> = items.iter().map(|i| i.trans.clone()).collect();
        let bgs: Vec<Option<[u8; 4]>> = items.iter().map(|i| i.bg_rgba).collect();
        let fgs: Vec<Option<[u8; 3]>> = items
            .iter()
            .map(|i| i.text_style.as_ref().and_then(|ts| ts.fg_rgb))
            .collect();
        let modes: Vec<MaskMode> = items.iter().map(|i| i.mask_mode).collect();
        let centered: Vec<bool> = items
            .iter()
            .map(|i| {
                i.text_style
                    .as_ref()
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

type ReproSession = LiveSession<CompositingCapture, PixelAwareJapaneseOcr, CompositingOverlay>;

fn spawn_session(
    state: &Arc<Mutex<CompositorState>>,
    worker: TranslationWorker,
    t0: Instant,
) -> ReproSession {
    LiveSession::with_worker(
        CompositingCapture {
            state: Arc::clone(state),
            composites_overlay_in_stream: false,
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
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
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
        session.step_once(now);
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
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, worker, t0);

    let mut now = wait_for_initial_render(&mut session, &state, t0, 1);
    let first_translation = translate_persona4("部屋で見てみる");
    let baseline = state.lock().unwrap().renders.len();
    state.lock().unwrap().visibility_events.clear();
    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = true;
        st.regions[2].visible_in_game = true;
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut step = 0usize;
    while Instant::now() < deadline {
        {
            let mut st = state.lock().unwrap();
            let v = if step % 2 == 0 { 52 } else { 32 };
            st.shimmer_rects = vec![(Rect::from_xywh(120, 122, 48, 12), [v, v, v])];
        }
        session.step_once(now);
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
fn choice_highlight_toggle_resamples_bg_patch_and_redraws_same_text() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[2].visible_in_game = false;
    }
    let t0 = Instant::now();
    let mut session = spawn_session(&state, spawn_immediate_worker(), t0);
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
    session.step_once(now);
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
    let mut session = spawn_session(&state, spawn_immediate_worker(), t0);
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
    session.step_once(now);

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
fn slow_llm_mid_flight_polarity_flip_never_commits_stale_bg_patch() {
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
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
    });

    let t0 = Instant::now();
    let mut session = spawn_session(&state, worker, t0);
    let mut now = t0;

    for _ in 0..20 {
        session.step_once(now);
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
        session.step_once(now);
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
fn stale_async_translation_is_rejected_when_source_text_vanishes_in_flight() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.regions[2].visible_in_game = false;
    }

    let release = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let release_worker = Arc::clone(&release);
    let entered_worker = Arc::clone(&entered);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        entered_worker.store(true, Ordering::SeqCst);
        while !release_worker.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
    });

    let t0 = Instant::now();
    let mut session = spawn_session(&state, worker, t0);
    let mut now = t0;

    for _ in 0..20 {
        session.step_once(now);
        now += Duration::from_millis(30);
        if entered.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(entered.load(Ordering::SeqCst), "worker should have received request");
    assert_eq!(session.engine().slots().len(), 1);

    {
        let mut st = state.lock().unwrap();
        st.regions[1].visible_in_game = false;
        st.renders.clear();
    }
    for v in [44u8, 88u8] {
        state.lock().unwrap().shimmer_rects =
            vec![(Rect::from_xywh(1050, 40, 160, 100), [v, v, v])];
        now += Duration::from_millis(150);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        session.engine().slots().is_empty(),
        "two changed empty observations must evict the vanished source before release"
    );

    release.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(30));
    now += Duration::from_millis(40);
    session.step_once(now);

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
    let now = Instant::now();
    let config = EngineConfig {
        source_lang: "ja".to_string(),
        target_lang: "en".to_string(),
        occlusion_mode: OcclusionMode::Clip,
        absence_threshold: 2,
        choice_absence_threshold: 2,
        retry_backoff: Duration::from_millis(750),
        scan_offset: (0, 0),
        scan_w: 1330,
        scan_h: 600,
        mon_w: 1330,
        mon_h: 600,
    };
    let mut engine = SceneEngine::new(config);
    let style = PresentationStyle {
        bg_patch: None,
        bg_rgba: Some([14, 15, 22, 238]),
        bg_gradient: None,
        text_style: None,
        mask_mode: MaskMode::InkPatch,
    };
    let dialogue = DialogueBlock {
        lines: Vec::new(),
        left: 140,
        top: 444,
        right: 560,
        bottom: 494,
        combined_text: "どうなってんだ一体…？".into(),
        avg_line_height: 50,
    };
    let effects = engine.step(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![ObservedBlock {
                block: dialogue,
                role: BlockRole::Dialogue,
                style: style.clone(),
                speaker: None,
            }],
            viewport_w: 1330,
            viewport_h: 600,
        },
        now,
    );
    let dialogue_fence = effects
        .iter()
        .find_map(|effect| match effect {
            EngineEffect::RequestTranslation(req) => Some(req.fence),
            _ => None,
        })
        .expect("dialogue translation must be requested");
    engine.step(
        EngineEvent::TranslationCompleted {
            fence: dialogue_fence,
            translation: "What's going on...?".to_string(),
            speaker: None,
        },
        now,
    );
    let choice = DialogueBlock {
        lines: Vec::new(),
        left: 80,
        top: 140,
        right: 300,
        bottom: 188,
        combined_text: "落ち着け".into(),
        avg_line_height: 48,
    };
    let choice_obs = ObservedBlock {
        block: choice,
        role: BlockRole::Choice,
        style,
        speaker: None,
    };

    let effects = engine.step(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![choice_obs.clone()],
            viewport_w: 1330,
            viewport_h: 600,
        },
        now,
    );
    assert!(effects
        .iter()
        .all(|effect| !matches!(effect, EngineEffect::CancelTranslation(_))));
    let dialogue_slot = engine
        .slots()
        .iter()
        .find(|slot| slot.content.displayed().is_some())
        .expect("1-frame OCR drop must keep the displayed dialogue");
    assert_eq!(dialogue_slot.absent_streak, 1);
    assert_eq!(
        dialogue_slot.content.displayed().unwrap().translation,
        "What's going on...?"
    );

    engine.step(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![choice_obs],
            viewport_w: 1330,
            viewport_h: 600,
        },
        now,
    );
    assert_eq!(engine.slots().len(), 1);
    assert!(
        engine.slots().iter().all(|slot| slot.content.displayed().is_none()),
        "2 consecutive OCR misses must evict the dialogue"
    );
}

#[test]
fn choices_plus_prompt_assigns_distinct_mask_modes_and_never_centers_dialogue() {
    use waytrans_core::types::MaskMode;

    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let t0 = Instant::now();
    let mut session = spawn_session(&state, spawn_immediate_worker(), t0);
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
    let mut session = spawn_session(&state, spawn_immediate_worker(), t0);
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
    let mut session = spawn_session(&state, spawn_immediate_worker(), t0);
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
        session.step_once(now);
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
        session.step_once(now);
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
    session.step_once(now);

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
        session.step_once(now);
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
    session.step_once(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("warm UP toggle must redraw on tick 1");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert!(st.ocr_calls > 0, "changed highlight frame must be observed by OCR");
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
    session.step_once(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("warm DOWN toggle must redraw on tick 1");
        let fgs = st.render_fgs.last().cloned().unwrap();
        assert!(st.ocr_calls > 0, "changed highlight frame must be observed by OCR");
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
    session.step_once(now);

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
    session.step_once(now);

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
    session.step_once(now);

    {
        let st = state.lock().unwrap();
        let updated_bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("expected redraw after observed choice highlight toggle");
        assert_eq!(updated_bgs.len(), 2);
        assert!(
            updated_bgs[0].map(|c| c[0] > 200).unwrap_or(false),
            "unobserved choice 0 must retain its prior light style on a single transient OCR miss; got {:?}",
            updated_bgs[0]
        );
        assert!(
            updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "observed choice 1 must resample light bg; got {:?}",
            updated_bgs[1]
        );
    }
    assert_eq!(session.engine().slots().len(), 2);
    assert!(
        session.engine().slots().iter().any(|slot| slot.absent_streak == 1),
        "one transient OCR miss must not evict the unobserved choice"
    );

    {
        let mut st = state.lock().unwrap();
        st.skip_ocr_region_idx = None;
        st.renders.clear();
        st.render_bgs.clear();
        st.shimmer_rects = vec![(Rect::from_xywh(1050, 40, 160, 100), [140, 140, 140])];
    }
    now += Duration::from_millis(150);
    session.step_once(now);

    {
        let st = state.lock().unwrap();
        let updated_bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("recovered OCR observation must redraw both choices");
        assert_eq!(updated_bgs.len(), 2);
        assert!(
            updated_bgs[0].map(|c| c[0] < 80).unwrap_or(false),
            "InkPatch choice 0 must resample dark bg once OCR recovers; got {:?}",
            updated_bgs[0]
        );
        assert!(
            updated_bgs[1].map(|c| c[0] > 200).unwrap_or(false),
            "InkPatch choice 1 must keep light bg; got {:?}",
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
    session.step_once(now);

    {
        let st = state.lock().unwrap();
        let bgs = st
            .render_bgs
            .last()
            .cloned()
            .expect("same-polarity pill dim (235 -> 224) must refresh overlay bg_rgba");
        assert!(st.ocr_calls > 0, "changed brightness frame must be observed by OCR");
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
            session.step_once(now);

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
fn stale_async_choice_translation_is_rejected_when_menu_fades_out() {
    let state = Arc::new(Mutex::new(CompositorState::persona4_scene()));
    let release = Arc::new(AtomicBool::new(false));
    let started_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release_worker = Arc::clone(&release);
    let started_worker = Arc::clone(&started_count);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        started_worker.fetch_add(1, Ordering::SeqCst);
        while !release_worker.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, worker, t0);
    let mut now = t0;
    session.step_once(now);
    for _ in 0..100 {
        if started_count.load(Ordering::SeqCst) == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        started_count.load(Ordering::SeqCst),
        3,
        "initial OCR must issue three in-flight translation requests"
    );
    assert_eq!(session.engine().slots().len(), 3);

    {
        let mut st = state.lock().unwrap();
        st.regions[0].visible_in_game = false;
        st.regions[1].visible_in_game = false;
        st.base_bg = [250, 250, 250];
        st.renders.clear();
    }
    for v in [60u8, 120u8] {
        state.lock().unwrap().shimmer_rects =
            vec![(Rect::from_xywh(1050, 40, 160, 100), [v, v, v])];
        now += Duration::from_millis(150);
        session.step_once(now);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        session.engine().slots().len(),
        1,
        "two changed empty-choice observations must evict the closed menu before release"
    );

    release.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(30));
    let prompt_translation = translate_persona4("マヨナカテレビを見てみようか…");
    for _ in 0..40 {
        now += Duration::from_millis(30);
        session.step_once(now);
        let done = state
            .lock()
            .unwrap()
            .renders
            .last()
            .is_some_and(|r| r.contains(&prompt_translation));
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let renders = state.lock().unwrap().renders.clone();
    let rendered = renders.last().cloned().unwrap_or_default();
    assert!(
        rendered.contains(&prompt_translation),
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
    let release = Arc::new(AtomicBool::new(false));
    let started_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let release_worker = Arc::clone(&release);
    let started_worker = Arc::clone(&started_count);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        started_worker.fetch_add(1, Ordering::SeqCst);
        while !release_worker.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(TranslationOutput {
            translation: translate_persona4(&req.block.combined_text),
            speaker: None,
        })
    });
    let t0 = Instant::now();
    let mut session = spawn_session(&state, worker, t0);
    let mut now = t0;
    session.step_once(now);
    for _ in 0..100 {
        if started_count.load(Ordering::SeqCst) == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        started_count.load(Ordering::SeqCst),
        3,
        "initial OCR must issue three in-flight translation requests"
    );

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
    now += Duration::from_millis(40);
    session.step_once(now);
    std::thread::sleep(Duration::from_millis(5));

    release.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(30));
    let choice0 = translate_persona4("部屋で見てみる");
    let choice1 = translate_persona4("まだ戻らない");
    let prompt = translate_persona4("マヨナカテレビを見てみようか…");
    for _ in 0..40 {
        now += Duration::from_millis(30);
        session.step_once(now);
        let done = {
            let st = state.lock().unwrap();
            st.renders.last().is_some_and(|r| {
                r.contains(&choice0) && r.contains(&choice1) && r.contains(&prompt)
            }) && st.render_bgs.last().map(|b| b.len() == 3).unwrap_or(false)
        };
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let st = state.lock().unwrap();
    let rendered = st.renders.last().cloned().unwrap_or_default();
    assert!(
        rendered.contains(&choice0),
        "deselected choice translation must survive toggle; rendered={rendered:?}"
    );
    assert!(
        rendered.contains(&choice1),
        "newly highlighted choice translation must survive toggle; rendered={rendered:?}"
    );
    assert!(
        rendered.contains(&prompt),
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
