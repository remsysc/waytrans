use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::tracking::{
    FrameEvidence, StickyEvidence, StickySubtitle, SubtitleReconciler, SurfacePalette,
};
use waytrans_core::types::{
    CaptureTrust, DialogueBlock, Frame, MaskMode, OcrEngine, OcrLine, OverlayItem, OverlayRenderer,
    Rect, Result, ScreenCapture,
};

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

impl OverlayRenderer for SceneOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        st.renders
            .push(items.iter().map(|i| i.trans.clone()).collect());
        st.render_rects.push(
            items
                .iter()
                .map(|i| (i.pos_x, i.pos_y, i.actual_w, i.est_height))
                .collect(),
        );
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
        st.overlay_visible = visible;
        st.visibility_events.push(visible);
        Ok(())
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
        req.context_blocks
            .iter()
            .map(|b| translate(&b.combined_text))
            .collect()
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
        session.tick(now);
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
        session.tick(*now);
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
        assert!(
            st.renders
                .last()
                .is_some_and(|r| r.iter().any(|t| t == "Shall we depart then?")),
            "dimming must not evict the existing full-line translation; renders={:?} events={:?}",
            st.renders,
            st.visibility_events
        );
        assert!(
            !st.renders.iter().any(|r| r.is_empty()),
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
    let last = st.renders.last().cloned().unwrap_or_default();
    assert_eq!(
        last,
        vec!["Shall we depart then?".to_string()],
        "left-prefix OCR must not replace the full translation with a tiny fragment; renders={:?}",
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

#[test]
fn reconciler_treats_low_contrast_prefix_as_fragment_not_replacement() {
    let src_rect = Rect::from_xywh(300, 230, 520, 34);
    let sticky = StickySubtitle {
        bg_patch: None,
        source_text: "それでは、早く出発しましょう。".into(),
        trans: "Shall we depart then?".into(),
        src_rect,
        pos_x: 300,
        pos_y: 230,
        font_size: 22,
        max_width: 520,
        est_height: 34,
        src_patch_sig: Some(vec![1; 256]),
        border_sig: None,
        bg_rgba: None,
        bg_gradient: None,
        text_style: None,
        surface_palette: SurfacePalette::default(),
        underlay_sig: None,
        right_tail_sig: None,
        mask_mode: MaskMode::InkPatch,
        miss_count: 0,
    };
    let prefix = DialogueBlock {
        lines: Vec::new(),
        left: 300,
        top: 230,
        right: 300 + 520 / 4,
        bottom: 264,
        combined_text: "それでは".into(),
        avg_line_height: 34,
    };

    let mut reconciler = SubtitleReconciler::new(2);
    let res = reconciler.reconcile(
        &[sticky],
        std::slice::from_ref(&prefix),
        std::slice::from_ref(&prefix),
        &FrameEvidence::with_source_unchanged(1, true),
    );

    assert_eq!(
        res.surviving.len(),
        1,
        "full-line sticky must survive a truncated prefix OCR result"
    );
    assert_eq!(res.surviving[0].trans, "Shall we depart then?");
    assert!(
        res.new_blocks.is_empty(),
        "prefix must not be queued as a new translatable block; new_blocks={:?}",
        res.new_blocks
    );
}

fn persona3_sticky(src_rect: Rect) -> StickySubtitle {
    StickySubtitle {
        bg_patch: None,
        source_text: "それでは、早く出発しましょう。".into(),
        trans: "Shall we depart then?".into(),
        src_rect,
        pos_x: src_rect.left,
        pos_y: src_rect.top,
        font_size: 22,
        max_width: src_rect.width(),
        est_height: src_rect.height(),
        src_patch_sig: Some(vec![1; 256]),
        border_sig: None,
        bg_rgba: None,
        bg_gradient: None,
        text_style: None,
        surface_palette: SurfacePalette::default(),
        underlay_sig: None,
        right_tail_sig: None,
        mask_mode: MaskMode::InkPatch,
        miss_count: 0,
    }
}

#[test]
fn reconciler_preserves_full_line_and_refreshes_patch_on_partial_prefix_despite_source_change()
{
    let src_rect = Rect::from_xywh(300, 230, 520, 34);
    let sticky = persona3_sticky(src_rect);
    let prefix = DialogueBlock {
        lines: Vec::new(),
        left: 300,
        top: 230,
        right: 300 + 520 / 4,
        bottom: 264,
        combined_text: "それでは".into(),
        avg_line_height: 34,
    };
    let evidence = FrameEvidence {
        sticky: vec![StickyEvidence {
            inplace_unchanged: false,
            source_unchanged: Some(false),
            source_luma_only: false,
            surface_only_change: false,
            refreshed_patch_sig: Some(vec![7; 256]),
        }],
    };

    let mut reconciler = SubtitleReconciler::new(2);
    let mut current = vec![sticky];
    for scan in 0..4 {
        let res = reconciler.reconcile(
            &current,
            std::slice::from_ref(&prefix),
            std::slice::from_ref(&prefix),
            &evidence,
        );
        assert_eq!(
            res.surviving.len(),
            1,
            "scan {scan}: full-line sticky must survive a partial prefix even when pixel evidence reports source_changed; new_blocks={:?}",
            res.new_blocks
        );
        assert_eq!(res.surviving[0].trans, "Shall we depart then?");
        assert_eq!(
            res.surviving[0].src_patch_sig,
            Some(vec![7; 256]),
            "scan {scan}: partial OCR of the same line must move the patch baseline to the new dimmed frame so subsequent empty/missed OCR is not treated as a source change"
        );
        assert!(
            res.new_blocks.is_empty(),
            "scan {scan}: truncated prefix must never be queued for translation; new_blocks={:?}",
            res.new_blocks
        );
        assert!(!res.removed_any);
        current = res.surviving;
    }
}

#[test]
fn reconciles_punctuation_and_space_omission_in_partial_prefix_as_fragment() {
    let src_rect = Rect::from_xywh(300, 230, 520, 34);
    let sticky = persona3_sticky(src_rect);
    let mut reconciler = SubtitleReconciler::new(2);
    for text in ["それでは早く", "それでは 早く", "それでは、早く"] {
        let prefix = DialogueBlock {
            lines: Vec::new(),
            left: 300,
            top: 230,
            right: 300 + 520 / 2,
            bottom: 264,
            combined_text: text.into(),
            avg_line_height: 34,
        };
        let res = reconciler.reconcile(
            std::slice::from_ref(&sticky),
            std::slice::from_ref(&prefix),
            std::slice::from_ref(&prefix),
            &FrameEvidence::with_source_unchanged(1, true),
        );
        assert_eq!(
            res.surviving.len(),
            1,
            "fragment {text:?} with omitted punctuation/spacing must still match the full source line"
        );
        assert!(
            res.new_blocks.is_empty(),
            "fragment {text:?} must not be queued; new_blocks={:?}",
            res.new_blocks
        );
    }
}

#[test]
fn luma_only_dimmed_sticky_is_not_scene_cut_evicted_by_disjoint_choice_ocr() {
    let src_rect = Rect::from_xywh(300, 230, 520, 34);
    let sticky = persona3_sticky(src_rect);
    let choice = DialogueBlock {
        lines: Vec::new(),
        left: 480,
        top: 120,
        right: 640,
        bottom: 160,
        combined_text: "はい".into(),
        avg_line_height: 40,
    };
    let evidence = FrameEvidence {
        sticky: vec![StickyEvidence {
            inplace_unchanged: false,
            source_unchanged: Some(true),
            source_luma_only: true,
            surface_only_change: false,
            refreshed_patch_sig: Some(vec![3; 256]),
        }],
    };
    let mut reconciler = SubtitleReconciler::new(2);
    let mut current = vec![sticky];
    for scan in 0..3 {
        let res = reconciler.reconcile(
            &current,
            std::slice::from_ref(&choice),
            std::slice::from_ref(&choice),
            &evidence,
        );
        assert_eq!(
            res.surviving.len(),
            1,
            "scan {scan}: dimmed dialogue box must not be evicted by the scene-cut gate just because OCR now sees only the choice menu; surviving={:?}",
            res.surviving
        );
        assert_eq!(res.surviving[0].trans, "Shall we depart then?");
        assert_eq!(res.surviving[0].src_patch_sig, Some(vec![3; 256]));
        assert!(!res.removed_any);
        current = res.surviving;
    }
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
        assert!(
            st.renders
                .last()
                .is_some_and(|r| r.iter().any(|t| t == "Shall we depart then?")),
            "dimming with a choice menu visible must keep the full dialogue translation; renders={:?}",
            st.renders
        );
        assert!(
            !st.renders.iter().any(|r| r.is_empty()),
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
    assert!(
        st.renders
            .last()
            .is_some_and(|r| r.iter().any(|t| t == "Shall we depart then?")),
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
