use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::settle::StaticHudFilter;
use waytrans_core::vn_layout::{VnLayoutTracker, VnSceneArchetype};
use waytrans_core::{
    Frame, OverlayItem, OverlayRenderer, Rect, Result as CoreResult, ScreenCapture,
};
use waytrans_ocr::{read_blocks_from_frame, TesseractOcr};

#[derive(Deserialize)]
struct ExpectedSpec {
    #[serde(default)]
    contains: Vec<String>,
    max_blocks: Option<usize>,
    #[serde(default)]
    mask_rects: Vec<[i32; 4]>,
}

#[test]
fn real_game_frames_match_expected_json() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures_dir = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures");

    let expected_raw =
        fs::read_to_string(fixtures_dir.join("expected.json")).expect("read expected.json");
    let specs: HashMap<String, ExpectedSpec> =
        serde_json::from_str(&expected_raw).expect("parse expected.json");

    let ocr = TesseractOcr::new(true, true);
    if ocr.check_available().is_err() {
        eprintln!("Skipping fixture OCR test: libtesseract not available");
        return;
    }

    for (name, spec) in specs {
        let img_path = fixtures_dir.join(format!("{name}.png"));
        if !img_path.exists() {
            eprintln!("Skipping missing local fixture: {}", img_path.display());
            continue;
        }
        let dyn_img = image::open(&img_path).expect("open fixture png").to_rgb8();
        let frame = Frame::new(dyn_img.width(), dyn_img.height(), dyn_img.into_raw());
        let masks: Vec<Rect> = spec
            .mask_rects
            .iter()
            .map(|&[x, y, w, h]| Rect::from_xywh(x, y, w, h))
            .collect();

        let blocks = read_blocks_from_frame(&ocr, &frame, "ja", 11, &masks, 30.0, 62.0)
            .expect("read_blocks_from_frame");
        let texts: Vec<String> = blocks.into_iter().map(|b| b.combined_text).collect();

        for want in &spec.contains {
            assert!(
                texts.iter().any(|t| t.contains(want)),
                "{name}: expected {want:?} in OCR blocks, got {texts:?}"
            );
        }
        if let Some(max_blocks) = spec.max_blocks {
            assert!(
                texts.len() <= max_blocks,
                "{name}: expected <= {max_blocks} blocks, got {texts:?}"
            );
        }
    }
}

struct FixtureCompositor {
    base_frame: Frame,
    overlay_rects: Vec<(Rect, [u8; 3])>,
    visible: bool,
    renders: Vec<Vec<String>>,
    visibility_events: Vec<bool>,
}

impl FixtureCompositor {
    fn composed(&self) -> Frame {
        let mut frame = self.base_frame.clone();
        if !self.visible {
            return frame;
        }
        let w = frame.width as usize;
        let h = frame.height as usize;
        for &(r, bg) in &self.overlay_rects {
            let x0 = r.left.clamp(0, w as i32) as usize;
            let x1 = r.right.clamp(0, w as i32) as usize;
            let y0 = r.top.clamp(0, h as i32) as usize;
            let y1 = r.bottom.clamp(0, h as i32) as usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = (y * w + x) * 3;
                    frame.rgb[idx..idx + 3].copy_from_slice(&bg);
                }
            }
            let bar_y0 = (y0 + 10).min(y1);
            let bar_y1 = (y0 + 18).min(y1);
            let bar_x0 = (x0 + 10).min(x1);
            let bar_x1 = x1.saturating_sub(10).max(bar_x0);
            let fg = if (bg[0] as u32 + bg[1] as u32 + bg[2] as u32) > 380 {
                [20, 22, 28]
            } else {
                [244, 246, 250]
            };
            for y in bar_y0..bar_y1 {
                for x in bar_x0..bar_x1 {
                    let idx = (y * w + x) * 3;
                    frame.rgb[idx..idx + 3].copy_from_slice(&fg);
                }
            }
        }
        frame
    }
}

struct FixtureCapture {
    shared: Arc<Mutex<FixtureCompositor>>,
}

impl ScreenCapture for FixtureCapture {
    fn capture(&mut self) -> CoreResult<Frame> {
        Ok(self.shared.lock().unwrap().composed())
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.shared.lock().unwrap();
        (0, 0, st.base_frame.width, st.base_frame.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        self.scan_geometry()
    }

    fn captures_own_overlay(&self) -> bool {
        true
    }
}

struct FixtureOverlay {
    shared: Arc<Mutex<FixtureCompositor>>,
}

impl OverlayRenderer for FixtureOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        scan_offset: (i32, i32),
    ) -> CoreResult<Vec<Rect>> {
        let mut st = self.shared.lock().unwrap();
        st.renders
            .push(items.iter().map(|i| i.trans.clone()).collect());
        let mut masks = Vec::with_capacity(items.len());
        let mut rects = Vec::with_capacity(items.len());
        for item in items.iter() {
            let r = Rect::from_xywh(
                item.pos_x - scan_offset.0,
                item.pos_y - scan_offset.1,
                item.actual_w.max(item.src_w + 16),
                item.est_height.max((item.src_bottom_mon - item.src_top_mon) + 12),
            );
            let bg = item
                .bg_rgba
                .map(|c| [c[0], c[1], c[2]])
                .unwrap_or([24, 26, 34]);
            masks.push(r);
            rects.push((r, bg));
        }
        st.overlay_rects = rects;
        Ok(masks)
    }

    fn set_visible(&mut self, visible: bool) -> CoreResult<()> {
        let mut st = self.shared.lock().unwrap();
        st.visible = visible;
        st.visibility_events.push(visible);
        Ok(())
    }
}

#[test]
fn real_persona4_fixture_stays_zero_blink_with_self_capturing_inplace_overlay() {
    let ocr = TesseractOcr::new(true, true);
    if ocr.check_available().is_err() {
        eprintln!("Skipping real fixture live blink test: libtesseract not available");
        return;
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures_dir = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures");

    let choices_path = fixtures_dir.join("choices_second_selected.png");
    let room_path = fixtures_dir.join("no_text_room.png");
    if !choices_path.exists() || !room_path.exists() {
        eprintln!("Skipping missing local fixtures");
        return;
    }

    let choices_img = image::open(&choices_path).expect("open choices png").to_rgb8();
    let choices_frame = Frame::new(
        choices_img.width(),
        choices_img.height(),
        choices_img.into_raw(),
    );
    let room_img = image::open(&room_path).expect("open room png").to_rgb8();
    let room_frame = Frame::new(room_img.width(), room_img.height(), room_img.into_raw());

    let shared = Arc::new(Mutex::new(FixtureCompositor {
        base_frame: choices_frame,
        overlay_rects: Vec::new(),
        visible: true,
        renders: Vec::new(),
        visibility_events: Vec::new(),
    }));

    let worker = TranslationWorker::spawn_with_fn(|req| {
        req.context_blocks
            .iter()
            .map(|b| format!("EN:{}", b.combined_text.trim()))
            .collect()
    });

    let t0 = Instant::now();
    let mut session = LiveSession::with_worker(
        FixtureCapture {
            shared: Arc::clone(&shared),
        },
        ocr,
        FixtureOverlay {
            shared: Arc::clone(&shared),
        },
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(150)),
        t0,
    );

    let mut now = t0;
    for _ in 0..30 {
        session.tick(now);
        std::thread::sleep(Duration::from_millis(5));
        now += Duration::from_millis(40);
        if shared
            .lock()
            .unwrap()
            .renders
            .last()
            .map(|r| r.len() >= 3)
            .unwrap_or(false)
        {
            break;
        }
    }

    {
        let mut st = shared.lock().unwrap();
        assert!(
            st.renders.last().map(|r| r.len() >= 3).unwrap_or(false),
            "expected all 3 Persona 4 blocks rendered; renders={:?}",
            st.renders
        );
        st.renders.clear();
        st.visibility_events.clear();
    }

    for _ in 0..15 {
        session.tick(now);
        now += Duration::from_millis(150);
    }

    {
        let st = shared.lock().unwrap();
        assert_eq!(
            st.renders.len(),
            0,
            "real Persona 4 frame must have 0 extra renders / blinks once settled; renders={:?}",
            st.renders
        );
        assert_eq!(
            st.visibility_events.len(),
            0,
            "real Persona 4 frame must have 0 hide-to-peek blinks once settled; vis={:?}",
            st.visibility_events
        );
    }

    {
        let mut st = shared.lock().unwrap();
        st.base_frame = room_frame;
        st.visibility_events.clear();
    }
    now += Duration::from_millis(700);
    session.tick(now);

    let st = shared.lock().unwrap();
    assert_eq!(
        st.renders.last(),
        Some(&Vec::<String>::new()),
        "switching to no_text_room.png must clear all subtitles on the next tick"
    );
    assert_eq!(st.visibility_events, vec![false, true]);
    drop(st);
    session.shutdown();
}

fn fixture_dirs() -> Vec<PathBuf> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    vec![
        manifest_dir
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("tests")
            .join("fixtures"),
        PathBuf::from("/home/rem/project/waytrans/tests/fixtures"),
    ]
}

#[test]
fn smart_vn_pipeline_never_merges_persona4_choices() {
    let ocr = TesseractOcr::new(true, true);
    if ocr.check_available().is_err() {
        eprintln!("Skipping smart VN pipeline fixture test: libtesseract not available");
        return;
    }

    let mut checked_choices = false;
    let mut visited = 0usize;

    for dir in fixture_dirs() {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }
            let name = path.file_stem().unwrap().to_string_lossy().to_string();
            let Ok(img) = image::open(&path) else { continue };
            let rgb = img.to_rgb8();
            let frame = Frame::new(rgb.width(), rgb.height(), rgb.into_raw());
            let Ok(raw) = read_blocks_from_frame(&ocr, &frame, "ja", 11, &[], 30.0, 62.0) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }

            let mut hud = StaticHudFilter::new(3);
            let filtered = hud.filter_scene(raw, frame.width as i32, frame.height as i32, (0, 0));
            let mut layout = VnLayoutTracker::new(12);
            let archetype = layout.classify(filtered, frame.width as i32, frame.height as i32);
            visited += 1;

            if name == "choices_second_selected" {
                checked_choices = true;
                assert!(
                    matches!(
                        &archetype,
                        VnSceneArchetype::ChoiceMenu { choices, .. } if choices.len() >= 2
                    ),
                    "choices_second_selected must classify as a choice menu, not a merged ADV block: {:?}",
                    archetype
                );
            }
        }
    }

    assert!(visited > 0, "expected at least one fixture to run through the VN pipeline");
    if !checked_choices {
        eprintln!("choices_second_selected.png not found in any fixture dir; skipping its assertion");
    }
}

fn char_error_rate(reference: &str, hypothesis: &str) -> f64 {
    let r: Vec<char> = reference.chars().filter(|c| !c.is_whitespace()).collect();
    let h: Vec<char> = hypothesis.chars().filter(|c| !c.is_whitespace()).collect();
    if r.is_empty() {
        return if h.is_empty() { 0.0 } else { 1.0 };
    }
    let mut prev: Vec<usize> = (0..=h.len()).collect();
    let mut curr = vec![0usize; h.len() + 1];
    for (i, &rc) in r.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &hc) in h.iter().enumerate() {
            let cost = usize::from(rc != hc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[h.len()] as f64 / r.len() as f64
}

#[test]
fn ab_benchmark_ocr_engines_on_fixtures() {
    use waytrans_ocr::{DynamicOcr, OcrBackendKind};

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures_dir = manifest_dir
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests")
        .join("fixtures");
    let expected_raw =
        fs::read_to_string(fixtures_dir.join("expected.json")).expect("read expected.json");
    let specs: HashMap<String, ExpectedSpec> =
        serde_json::from_str(&expected_raw).expect("parse expected.json");

    let mut loaded_frames: Vec<(String, Frame, ExpectedSpec)> = Vec::new();
    for (name, spec) in specs {
        let img_path = fixtures_dir.join(format!("{name}.png"));
        if !img_path.exists() {
            continue;
        }
        let dyn_img = image::open(&img_path).expect("open fixture png").to_rgb8();
        let frame = Frame::new(dyn_img.width(), dyn_img.height(), dyn_img.into_raw());
        loaded_frames.push((name, frame, spec));
    }
    if loaded_frames.is_empty() {
        return;
    }

    let engines = [
        ("tesseract", DynamicOcr::new(OcrBackendKind::Tesseract, true, true, None)),
        ("onnx", DynamicOcr::new(OcrBackendKind::Onnx, true, true, None)),
        ("meiki", DynamicOcr::new(OcrBackendKind::Meiki, true, true, None)),
    ];

    for (engine_name, engine) in engines {
        if let Err(err) = engine.check_available() {
            eprintln!("[ocr-bench] {engine_name}: skipped ({err})");
            continue;
        }
        let mut total_cer = 0.0;
        let mut cer_samples = 0usize;
        let mut total_ms = 0.0;
        let mut total_blocks = 0usize;

        for (name, frame, spec) in &loaded_frames {
            let masks: Vec<Rect> = spec
                .mask_rects
                .iter()
                .map(|&[x, y, w, h]| Rect::from_xywh(x, y, w, h))
                .collect();
            let t0 = Instant::now();
            let blocks = read_blocks_from_frame(&engine, frame, "ja", 11, &masks, 30.0, 62.0)
                .unwrap_or_else(|e| {
                    eprintln!("[ocr-bench] {engine_name} ERR: {e}");
                    Vec::new()
                });
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            total_ms += elapsed_ms;
            total_blocks += blocks.len().max(1);

            for b in &blocks {
                eprintln!(
                    "[ocr-bench]   {engine_name} block ({},{} {}x{}): {:?}",
                    b.left,
                    b.top,
                    b.width(),
                    b.height(),
                    b.combined_text
                );
            }
            let joined: String = blocks
                .iter()
                .map(|b| b.combined_text.as_str())
                .collect::<Vec<_>>()
                .join("");
            if !spec.contains.is_empty() {
                let expected_joined = spec.contains.join("");
                let cer = char_error_rate(&expected_joined, &joined);
                total_cer += cer;
                cer_samples += 1;
                eprintln!(
                    "[ocr-bench] {engine_name} | {name}: blocks={} elapsed={elapsed_ms:.1}ms filtered_cer={cer:.3}",
                    blocks.len()
                );
            }
            if let Some(max_blocks) = spec.max_blocks {
                assert!(
                    blocks.len() <= max_blocks,
                    "[{engine_name}] {name}: expected <= {max_blocks} blocks, got {:?}",
                    blocks.iter().map(|b| &b.combined_text).collect::<Vec<_>>()
                );
            }
        }
        let avg_cer = if cer_samples > 0 {
            total_cer / cer_samples as f64
        } else {
            0.0
        };
        let per_block_ms = total_ms / total_blocks.max(1) as f64;
        eprintln!(
            "[ocr-bench] SUMMARY {engine_name}: filtered_avg_cer={avg_cer:.3} per_block={per_block_ms:.1}ms total={total_ms:.1}ms"
        );
        assert!(
            avg_cer < 0.12,
            "[{engine_name}] filtered dialogue avg CER {avg_cer:.3} exceeded 0.12 threshold"
        );
    }
}


