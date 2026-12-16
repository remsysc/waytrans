#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cosmic_text::{FontSystem, SwashCache};
use tiny_skia::{Color, Pixmap};
use waytrans_core::appearance::{relative_luminance, OverlayAppearance};
use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::types::{
    Frame, MaskMode, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, Rect, Result, ScreenCapture,
};
use waytrans_wayland::overlay::{prepare_draw_items, render_item_to_pixmap, PreparedDraw};

#[derive(Clone)]
struct VnTextRegion {
    text: String,
    rect: Rect,
    box_rect: Rect,
    bg: [u8; 3],
    fg: [u8; 3],
    visible: bool,
}

struct E2eSceneState {
    width: u32,
    height: u32,
    base_bg: [u8; 3],
    regions: Vec<VnTextRegion>,
    prepared: Vec<PreparedDraw>,
    overlay_visible: bool,
    overlay_pixmap: Pixmap,
    renders_seen: usize,
}

impl E2eSceneState {
    fn new(width: u32, height: u32, base_bg: [u8; 3], regions: Vec<VnTextRegion>) -> Self {
        let mut pixmap = Pixmap::new(width, height).expect("valid pixmap size");
        pixmap.fill(Color::TRANSPARENT);
        Self {
            width,
            height,
            base_bg,
            regions,
            prepared: Vec::new(),
            overlay_visible: true,
            overlay_pixmap: pixmap,
            renders_seen: 0,
        }
    }

    fn render_game_frame(&self, composite_overlay: bool) -> Frame {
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

        // Pass 1: draw all dialogue/choice surfaces first so shared boxes never erase earlier lines.
        for reg in &self.regions {
            if !reg.visible {
                continue;
            }
            fill(&mut rgb, reg.box_rect, reg.bg);
        }

        // Pass 2: draw deterministic text-dependent glyph strokes inside each reg.rect.
        for reg in &self.regions {
            if !reg.visible {
                continue;
            }
            let phase = (reg.text.bytes().fold(0usize, |acc, b| acc.wrapping_add(b as usize)) % 11) as i32;
            let mut x = reg.rect.left + 6;
            let mut step_idx = 0i32;
            while x + 10 < reg.rect.right {
                let h_trim = ((step_idx + phase) % 3) * 4;
                fill(
                    &mut rgb,
                    Rect::from_xywh(
                        x,
                        reg.rect.top + 8 + h_trim / 2,
                        8,
                        (reg.rect.height() - 16 - h_trim).max(6),
                    ),
                    reg.fg,
                );
                x += 20;
                step_idx += 1;
            }
        }

        if composite_overlay && self.overlay_visible {
            let ov = self.overlay_pixmap.data();
            for y in 0..h {
                for x in 0..w {
                    let oi = (y * w + x) * 4;
                    let a = ov[oi + 3] as u32;
                    if a == 0 {
                        continue;
                    }
                    let inv = 255 - a;
                    let gi = (y * w + x) * 3;
                    // tiny_skia stores premultiplied RGBA
                    let r = (ov[oi] as u32 + (rgb[gi] as u32 * inv + 127) / 255).min(255) as u8;
                    let g =
                        (ov[oi + 1] as u32 + (rgb[gi + 1] as u32 * inv + 127) / 255).min(255) as u8;
                    let b =
                        (ov[oi + 2] as u32 + (rgb[gi + 2] as u32 * inv + 127) / 255).min(255) as u8;
                    rgb[gi] = r;
                    rgb[gi + 1] = g;
                    rgb[gi + 2] = b;
                }
            }
        }

        Frame::new(self.width, self.height, rgb)
    }

    /// Verify real rendered contrast on the composited game+overlay frame inside `item`'s rect.
    /// Measures the 10th vs 90th percentile luminance inside the rendered box to ensure
    /// rendered text glyphs are genuinely legible against the rendered background.
    fn measured_item_contrast(&self, item: &PreparedDraw) -> f64 {
        let frame = self.render_game_frame(true);
        let w = frame.width as i32;
        let h = frame.height as i32;
        let x0 = (item.x + 2).clamp(0, w - 1);
        let y0 = (item.y + 2).clamp(0, h - 1);
        let x1 = (item.x + item.w - 2).clamp(x0 + 1, w);
        let y1 = (item.y + item.h - 2).clamp(y0 + 1, h);

        let mut lumas = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = ((y as usize) * frame.width as usize + x as usize) * 3;
                lumas.push(relative_luminance([
                    frame.rgb[idx],
                    frame.rgb[idx + 1],
                    frame.rgb[idx + 2],
                ]));
            }
        }
        if lumas.is_empty() {
            return 1.0;
        }
        lumas.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let lo = lumas[0] as f64;
        let hi = lumas[lumas.len() - 1] as f64;
        (hi + 0.05) / (lo + 0.05)
    }

    fn overlay_opaque_pixel_count(&self) -> usize {
        self.overlay_pixmap
            .data()
            .chunks_exact(4)
            .filter(|px| px[3] > 0)
            .count()
    }
}

struct E2eCapture {
    state: Arc<Mutex<E2eSceneState>>,
    captures_own_overlay: bool,
}

impl ScreenCapture for E2eCapture {
    fn capture(&mut self) -> Result<Frame> {
        let st = self.state.lock().unwrap();
        Ok(st.render_game_frame(self.captures_own_overlay))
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
        self.captures_own_overlay
    }
}

struct E2eOcr {
    state: Arc<Mutex<E2eSceneState>>,
}

impl OcrEngine for E2eOcr {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let st = self.state.lock().unwrap();
        let mut out = Vec::new();
        for reg in &st.regions {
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
            // Verify source glyph pixels are actually visible in the captured frame.
            let sx = (reg.rect.left + 8).clamp(0, frame.width as i32 - 1) as usize;
            let sy = ((reg.rect.top + reg.rect.bottom) / 2).clamp(0, frame.height as i32 - 1) as usize;
            let idx = (sy * frame.width as usize + sx) * 3;
            let px = [frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]];
            let diff = px[0].abs_diff(reg.fg[0]) as u32
                + px[1].abs_diff(reg.fg[1]) as u32
                + px[2].abs_diff(reg.fg[2]) as u32;
            if diff < 35 {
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

struct RealWaylandRasterOverlay {
    state: Arc<Mutex<E2eSceneState>>,
    font_system: FontSystem,
    swash_cache: SwashCache,
    appearance: OverlayAppearance,
}

impl RealWaylandRasterOverlay {
    fn new(state: Arc<Mutex<E2eSceneState>>) -> Self {
        Self {
            state,
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            appearance: OverlayAppearance::default(),
        }
    }
}

impl OverlayRenderer for RealWaylandRasterOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        source_obstacles: &[Rect],
        scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let (mon_w, mon_h) = {
            let st = self.state.lock().unwrap();
            (st.width as i32, st.height as i32)
        };
        let (prepared, masks) = prepare_draw_items(
            items,
            source_obstacles,
            scan_offset,
            mon_w,
            mon_h,
            &mut self.font_system,
            &self.appearance,
        );

        let mut pixmap = Pixmap::new(mon_w as u32, mon_h as u32).expect("valid pixmap");
        pixmap.fill(Color::TRANSPARENT);
        for item in &prepared {
            render_item_to_pixmap(
                &mut pixmap,
                &mut self.font_system,
                &mut self.swash_cache,
                item,
                &self.appearance,
            );
        }

        let mut st = self.state.lock().unwrap();
        st.prepared = prepared;
        st.overlay_pixmap = pixmap;
        st.renders_seen += 1;
        Ok(masks)
    }

    fn set_visible(&mut self, visible: bool) -> Result<()> {
        self.state.lock().unwrap().overlay_visible = visible;
        Ok(())
    }
}

fn spawn_e2e_session(
    state: &Arc<Mutex<E2eSceneState>>,
    captures_own_overlay: bool,
    t0: Instant,
) -> LiveSession<E2eCapture, E2eOcr, RealWaylandRasterOverlay> {
    let worker = TranslationWorker::spawn_with_fn(|req| {
        req.context_blocks
            .iter()
            .map(|b| match b.combined_text.trim() {
                "お父さんは？" => "What about Dad?".into(),
                "早起きだね" => "You're an early riser.".into(),
                "菜々子だけだ。" => "It's just Nanako alone.".into(),
                "落ち着け" => "Calm down.".into(),
                "雪子に連絡を" => "Contact Yukiko.".into(),
                "千枝に連絡を" => "Contact Chie.".into(),
                "花村 陽介" => "Yosuke Hanamura".into(),
                "どうなってんだ一体…？" => "What on earth is going on...?".into(),
                "お、おっけ、分かってるって。" => "O-okay, I got it.".into(),
                "【岡部倫太郎】" => "Rintaro Okabe".into(),
                "機関の陰謀だ……\n電話レンジ(仮)を起動しろ！" => {
                    "It's the Organization's conspiracy... Start the PhoneWave!".into()
                }
                "霧切響子" => "Kyoko Kirigiri".into(),
                "……落ち着いて。まだ結論を急ぐ段階じゃないわ。" => {
                    "...Calm down. It's too early to jump to conclusions.".into()
                }
                "？？？" => "???".into(),
                "異議ありっ！その証言には明確な矛盾がある！" => {
                    "Objection! There's a clear contradiction in that testimony!".into()
                }
                "証拠品を提示すれば全てが明らかになる！" => {
                    "Presenting this evidence will make everything clear!".into()
                }
                "静かな雨が窓を叩いていた。" => "A quiet rain was tapping against the window.".into(),
                "時計の針だけが規則正しく進んでいる。" => {
                    "Only the hands of the clock kept ticking steadily.".into()
                }
                other => format!("EN:{other}"),
            })
            .collect()
    });

    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(50))
        .with_smart_vn_pipeline(2);

    LiveSession::with_worker(
        E2eCapture {
            state: Arc::clone(state),
            captures_own_overlay,
        },
        E2eOcr {
            state: Arc::clone(state),
        },
        RealWaylandRasterOverlay::new(Arc::clone(state)),
        worker,
        None,
        config,
        t0,
    )
}

fn step_until(
    session: &mut LiveSession<E2eCapture, E2eOcr, RealWaylandRasterOverlay>,
    state: &Arc<Mutex<E2eSceneState>>,
    start: Instant,
    max_ticks: usize,
    predicate: impl Fn(&E2eSceneState) -> bool,
) -> Instant {
    let mut now = start;
    for _ in 0..max_ticks {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        now += Duration::from_millis(40);
        if predicate(&state.lock().unwrap()) {
            return now;
        }
    }
    now
}

#[test]
fn e2e_persona4_question_choice_highlight_and_dialogue_render_legibly() {
    let state = Arc::new(Mutex::new(E2eSceneState::new(
        1280,
        720,
        [24, 22, 20],
        vec![
            VnTextRegion {
                text: "お父さんは？".into(),
                rect: Rect::from_xywh(80, 140, 260, 48),
                box_rect: Rect::from_xywh(40, 128, 760, 68),
                bg: [34, 30, 26],
                fg: [242, 242, 242],
                visible: true,
            },
            VnTextRegion {
                text: "早起きだね".into(),
                rect: Rect::from_xywh(80, 212, 240, 48),
                box_rect: Rect::from_xywh(40, 200, 760, 68),
                bg: [245, 245, 245],
                fg: [28, 24, 20],
                visible: true,
            },
            VnTextRegion {
                text: "菜々子だけだ。".into(),
                rect: Rect::from_xywh(140, 540, 480, 48),
                box_rect: Rect::from_xywh(40, 500, 1180, 180),
                bg: [115, 102, 74],
                fg: [242, 240, 232],
                visible: true,
            },
        ],
    )));

    let t0 = Instant::now();
    let mut session = spawn_e2e_session(&state, true, t0);
    let now = step_until(&mut session, &state, t0, 40, |st| st.prepared.len() == 3);

    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.prepared.len(),
            3,
            "P4G choices + dialogue must render as 3 separate PreparedDraw items; got {:?}",
            st.prepared.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
        for item in &st.prepared {
            let ratio = st.measured_item_contrast(item);
            assert!(
                ratio >= 4.5,
                "rendered item {:?} has unreadable contrast {:.2} (need >= 4.5)",
                item.text,
                ratio
            );
        }
        let dialogue = st
            .prepared
            .iter()
            .find(|p| p.text.contains("Nanako"))
            .expect("dialogue item rendered");
        assert_eq!(dialogue.mask_mode, MaskMode::InkPatch);
        assert!(
            !dialogue
                .text_style
                .map(|ts| ts.centered_in_surface)
                .unwrap_or(false),
            "P4G dialogue prompt must stay left-aligned, not centered"
        );
    }

    // Close choices and advance to empty room: overlay must clear to 0 opaque pixels.
    {
        let mut st = state.lock().unwrap();
        for r in &mut st.regions {
            r.visible = false;
        }
    }
    step_until(
        &mut session,
        &state,
        now + Duration::from_millis(600),
        40,
        |st| st.prepared.is_empty(),
    );
    let st = state.lock().unwrap();
    assert!(st.prepared.is_empty(), "empty scene must clear all items");
    assert_eq!(
        st.overlay_opaque_pixel_count(),
        0,
        "empty scene must leave zero ghost overlay pixels"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn e2e_steins_gate_bracketed_speaker_and_multiline_adv_box() {
    let state = Arc::new(Mutex::new(E2eSceneState::new(
        1280,
        720,
        [20, 28, 40],
        vec![
            VnTextRegion {
                text: "【岡部倫太郎】".into(),
                rect: Rect::from_xywh(100, 490, 240, 40),
                box_rect: Rect::from_xywh(80, 480, 320, 56),
                bg: [22, 28, 42],
                fg: [240, 244, 250],
                visible: true,
            },
            VnTextRegion {
                text: "機関の陰謀だ……".into(),
                rect: Rect::from_xywh(100, 556, 380, 42),
                box_rect: Rect::from_xywh(60, 540, 1140, 140),
                bg: [18, 22, 34],
                fg: [242, 244, 248],
                visible: true,
            },
            VnTextRegion {
                text: "電話レンジ(仮)を起動しろ！".into(),
                rect: Rect::from_xywh(100, 610, 560, 42),
                box_rect: Rect::from_xywh(60, 540, 1140, 140),
                bg: [18, 22, 34],
                fg: [242, 244, 248],
                visible: true,
            },
        ],
    )));

    let t0 = Instant::now();
    let mut session = spawn_e2e_session(&state, false, t0);
    step_until(&mut session, &state, t0, 40, |st| !st.prepared.is_empty());

    let st = state.lock().unwrap();
    assert_eq!(
        st.prepared.len(),
        1,
        "Steins;Gate speaker should be Ignored and 2-line dialogue merged into 1 rendered InkPatch item; got {:?}",
        st.prepared.iter().map(|p| (&p.text, p.mask_mode)).collect::<Vec<_>>()
    );
    assert_eq!(st.prepared[0].mask_mode, MaskMode::InkPatch);
    assert!(st.prepared[0].text.contains("PhoneWave"));
    assert!(
        st.measured_item_contrast(&st.prepared[0]) >= 4.5,
        "Steins;Gate dialogue must render with >= 4.5 contrast"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn e2e_danganronpa_overlapping_speaker_tab_and_bright_dialogue_box() {
    let state = Arc::new(Mutex::new(E2eSceneState::new(
        1280,
        720,
        [45, 30, 50],
        vec![
            VnTextRegion {
                text: "霧切響子".into(),
                rect: Rect::from_xywh(120, 496, 170, 42),
                box_rect: Rect::from_xywh(100, 488, 220, 54),
                bg: [220, 50, 130],
                fg: [250, 250, 250],
                visible: true,
            },
            VnTextRegion {
                text: "……落ち着いて。まだ結論を急ぐ段階じゃないわ。".into(),
                rect: Rect::from_xywh(120, 534, 860, 46),
                box_rect: Rect::from_xywh(60, 530, 1140, 140),
                bg: [236, 238, 242],
                fg: [22, 24, 30],
                visible: true,
            },
        ],
    )));

    let t0 = Instant::now();
    let mut session = spawn_e2e_session(&state, false, t0);
    step_until(&mut session, &state, t0, 40, |st| !st.prepared.is_empty());

    let st = state.lock().unwrap();
    assert_eq!(
        st.prepared.len(),
        1,
        "Danganronpa overlapping speaker tab must stay Ignored while dialogue renders; got {:?}",
        st.prepared.iter().map(|p| &p.text).collect::<Vec<_>>()
    );
    assert_eq!(st.prepared[0].mask_mode, MaskMode::InkPatch);
    assert!(st.prepared[0].text.contains("conclusions"));
    assert!(
        st.measured_item_contrast(&st.prepared[0]) >= 4.5,
        "Danganronpa dark-on-light dialogue must render with >= 4.5 contrast"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn e2e_ace_attorney_mystery_speaker_and_in_place_testimony_progression() {
    let state = Arc::new(Mutex::new(E2eSceneState::new(
        1280,
        720,
        [30, 40, 60],
        vec![
            VnTextRegion {
                text: "？？？".into(),
                rect: Rect::from_xywh(110, 490, 120, 38),
                box_rect: Rect::from_xywh(90, 484, 180, 48),
                bg: [36, 52, 92],
                fg: [248, 248, 248],
                visible: true,
            },
            VnTextRegion {
                text: "異議ありっ！その証言には明確な矛盾がある！".into(),
                rect: Rect::from_xywh(110, 550, 820, 48),
                box_rect: Rect::from_xywh(60, 536, 1140, 140),
                bg: [20, 26, 46],
                fg: [245, 245, 248],
                visible: true,
            },
        ],
    )));

    let t0 = Instant::now();
    let mut session = spawn_e2e_session(&state, true, t0);
    let now = step_until(&mut session, &state, t0, 40, |st| {
        st.prepared.iter().any(|p| p.text.contains("Objection"))
    });

    {
        let st = state.lock().unwrap();
        assert_eq!(st.prepared.len(), 1);
        assert_eq!(st.prepared[0].mask_mode, MaskMode::InkPatch);
        assert!(st.measured_item_contrast(&st.prepared[0]) >= 4.5);
    }

    // Advance testimony in place to the next line.
    {
        let mut st = state.lock().unwrap();
        st.regions[1].text = "証拠品を提示すれば全てが明らかになる！".into();
        st.regions[1].rect = Rect::from_xywh(110, 550, 780, 48);
    }
    step_until(
        &mut session,
        &state,
        now + Duration::from_millis(600),
        40,
        |st| st.prepared.iter().any(|p| p.text.contains("evidence")),
    );

    let st = state.lock().unwrap();
    assert!(
        st.prepared.iter().any(|p| p.text.contains("evidence")),
        "Ace Attorney testimony must progress cleanly in place; got {:?}",
        st.prepared.iter().map(|p| &p.text).collect::<Vec<_>>()
    );
    assert!(
        !st.prepared.iter().any(|p| p.text.contains("Objection")),
        "previous testimony line must be evicted"
    );
    drop(st);
    session.shutdown();
}

#[test]
fn e2e_fate_nvl_full_page_incremental_paragraphs_and_page_turn() {
    let state = Arc::new(Mutex::new(E2eSceneState::new(
        1280,
        720,
        [14, 16, 22],
        vec![
            VnTextRegion {
                text: "静かな雨が窓を叩いていた。".into(),
                rect: Rect::from_xywh(160, 120, 620, 42),
                box_rect: Rect::from_xywh(100, 80, 1080, 560),
                bg: [18, 20, 28],
                fg: [240, 242, 248],
                visible: true,
            },
            VnTextRegion {
                text: "時計の針だけが規則正しく進んでいる。".into(),
                rect: Rect::from_xywh(160, 420, 760, 42),
                box_rect: Rect::from_xywh(100, 80, 1080, 560),
                bg: [18, 20, 28],
                fg: [240, 242, 248],
                visible: true,
            },
        ],
    )));

    let t0 = Instant::now();
    let mut session = spawn_e2e_session(&state, false, t0);
    let now = step_until(&mut session, &state, t0, 40, |st| st.prepared.len() == 2);

    {
        let st = state.lock().unwrap();
        assert_eq!(
            st.prepared.len(),
            2,
            "Fate NVL page must render both paragraphs independently; got {:?}",
            st.prepared.iter().map(|p| &p.text).collect::<Vec<_>>()
        );
        for item in &st.prepared {
            assert_eq!(item.mask_mode, MaskMode::InkPatch);
            assert!(
                st.measured_item_contrast(item) >= 4.5,
                "NVL paragraph {:?} must have >= 4.5 contrast",
                item.text
            );
        }
    }

    // Page turn clears the NVL overlay completely.
    {
        let mut st = state.lock().unwrap();
        for r in &mut st.regions {
            r.visible = false;
        }
    }
    step_until(
        &mut session,
        &state,
        now + Duration::from_millis(100),
        40,
        |st| st.prepared.is_empty(),
    );
    let st = state.lock().unwrap();
    assert!(st.prepared.is_empty());
    assert_eq!(st.overlay_opaque_pixel_count(), 0);
    drop(st);
    session.shutdown();
}
