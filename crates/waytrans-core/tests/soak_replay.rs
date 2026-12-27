use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use waytrans_core::runtime::{LiveSession, LiveSessionConfig, TranslationOutput, TranslationWorker};
use waytrans_core::types::{
    CaptureTrust, Frame, OcrEngine, OcrLine, OverlayItem, OverlayPresenter, Rect, RenderPlan, Result,
    ScreenCapture,
};

#[derive(Debug, Clone, Deserialize)]
struct ReplayManifest {
    sequences: Vec<ReplaySequence>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplaySequence {
    id: String,
    frames: Vec<ReplayFrameSpec>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplayFrameSpec {
    regions: Vec<ReplayRegion>,
    expected_count: usize,
    expected_contains: Vec<String>,
    expect_zero_ghosts_from_prev: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplayRegion {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    text: String,
}

#[derive(Debug, Clone, Default)]
struct LoopMetrics {
    loop_idx: usize,
    renders: usize,
    blinks_after_settle: usize,
    surviving_ghosts: usize,
}

#[derive(Debug, Clone, Default)]
struct LatencyReport {
    scene_change_p50_ms: f64,
    scene_change_p95_ms: f64,
    queue_wait_p50_ms: f64,
    queue_wait_p95_ms: f64,
    cache_hit_rate: f64,
    ocr_calls_per_settled_scene: f64,
}

fn percentile_ms(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = (((sorted.len() as f64) * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

struct SoakState {
    width: u32,
    height: u32,
    bg_rgb: [u8; 3],
    pulse: u8,
    regions: Vec<ReplayRegion>,
    cached_frame: Frame,
    active_items: Vec<OverlayItem>,
    render_count: usize,
    hide_count: usize,
    ocr_calls: usize,
    inject_synthetic_ghost: Option<String>,
}

impl SoakState {
    fn render_frame(width: u32, height: u32, bg_rgb: [u8; 3], regions: &[ReplayRegion], pulse: u8) -> Frame {
        let mut rgb = vec![0u8; (width * height * 3) as usize];
        let bg = [
            bg_rgb[0].saturating_add(pulse),
            bg_rgb[1].saturating_add(pulse),
            bg_rgb[2].saturating_add(pulse),
        ];
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&bg);
        }
        for (i, r) in regions.iter().enumerate() {
            let fg = [235u8.saturating_sub((i as u8) * 15), 240, 248];
            let x0 = r.x.clamp(0, width as i32 - 1) as usize;
            let x1 = (r.x + r.w).clamp(0, width as i32) as usize;
            let y0 = r.y.clamp(0, height as i32 - 1) as usize;
            let y1 = (r.y + r.h).clamp(0, height as i32) as usize;
            for y in (y0..y1).step_by(2) {
                for x in (x0..x1).step_by(3) {
                    let idx = (y * width as usize + x) * 3;
                    rgb[idx] = fg[0];
                    rgb[idx + 1] = fg[1];
                    rgb[idx + 2] = fg[2];
                }
            }
        }
        Frame { width, height, rgb }
    }

    fn new(bg_rgb: [u8; 3], regions: Vec<ReplayRegion>) -> Self {
        let cached_frame = Self::render_frame(1280, 720, bg_rgb, &regions, 0);
        Self {
            width: 1280,
            height: 720,
            bg_rgb,
            pulse: 0,
            regions,
            cached_frame,
            active_items: Vec::new(),
            render_count: 0,
            hide_count: 0,
            ocr_calls: 0,
            inject_synthetic_ghost: None,
        }
    }

    fn set_scene(&mut self, bg_rgb: [u8; 3], regions: Vec<ReplayRegion>) {
        self.bg_rgb = bg_rgb;
        self.regions = regions;
        self.cached_frame = Self::render_frame(self.width, self.height, self.bg_rgb, &self.regions, self.pulse);
    }

    fn toggle_pulse(&mut self) {
        self.pulse ^= 32;
        self.cached_frame = Self::render_frame(self.width, self.height, self.bg_rgb, &self.regions, self.pulse);
    }

    fn build_frame(&self) -> Frame {
        self.cached_frame.clone()
    }
}

struct SoakCapture {
    state: Arc<Mutex<SoakState>>,
}

impl ScreenCapture for SoakCapture {
    fn capture(&mut self) -> Result<Frame> {
        Ok(self.state.lock().unwrap().build_frame())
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

struct SoakOcr {
    state: Arc<Mutex<SoakState>>,
}

impl OcrEngine for SoakOcr {
    fn read_lines(
        &self,
        _frame: &Frame,
        _mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let mut st = self.state.lock().unwrap();
        st.ocr_calls += 1;
        Ok(st
            .regions
            .iter()
            .map(|r| OcrLine {
                text: r.text.clone(),
                left: r.x,
                top: r.y,
                width: r.w,
                height: r.h,
                conf: 95.0,
            })
            .collect())
    }
}

struct SoakOverlay {
    state: Arc<Mutex<SoakState>>,
}

impl OverlayPresenter for SoakOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        st.active_items = plan.items.clone();
        st.render_count += 1;
        if !plan.visible {
            st.hide_count += 1;
        }
        Ok(plan
            .items
            .iter()
            .map(|i| {
                Rect::from_xywh(
                    i.pos_x,
                    i.pos_y,
                    i.actual_w.max(i.max_width).max(40),
                    i.est_height.max(20),
                )
            })
            .collect())
    }
}

fn load_replay_manifest() -> ReplayManifest {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/replay_sequences.json");
    let raw = std::fs::read_to_string(&path).expect("read replay_sequences.json");
    serde_json::from_str(&raw).expect("parse replay_sequences.json")
}

fn run_soak(
    loops: usize,
    inject_ghost: bool,
    extra_scene_delay_ms: u64,
) -> std::result::Result<(Vec<LoopMetrics>, LatencyReport), String> {
    let manifest = load_replay_manifest();
    let palettes: [[u8; 3]; 6] = [
        [24, 30, 44],
        [52, 34, 48],
        [18, 50, 42],
        [68, 52, 30],
        [36, 42, 64],
        [60, 28, 36],
    ];

    let first_regions = manifest.sequences[0].frames[0].regions.clone();
    let state = Arc::new(Mutex::new(SoakState::new(palettes[0], first_regions)));
    let cache = Arc::new(Mutex::new(
        std::collections::HashMap::<String, String>::new(),
    ));
    let cache_hits = Arc::new(Mutex::new(0usize));
    let total_reqs = Arc::new(Mutex::new(0usize));
    let queue_waits_ms = Arc::new(Mutex::new(Vec::<f64>::new()));

    let cache_c = Arc::clone(&cache);
    let hits_c = Arc::clone(&cache_hits);
    let reqs_c = Arc::clone(&total_reqs);
    let waits_c = Arc::clone(&queue_waits_ms);
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let start = Instant::now();
        let target_key = req.block.combined_text.trim().to_string();
        let mut cache_guard = cache_c.lock().unwrap();
        let mut target = format!("EN:{}", target_key);
        for b in &req.context_blocks {
            let key = b.combined_text.trim().to_string();
            *reqs_c.lock().unwrap() += 1;
            let tr = if let Some(hit) = cache_guard.get(&key) {
                *hits_c.lock().unwrap() += 1;
                hit.clone()
            } else {
                let tr = format!("EN:{}", key);
                cache_guard.insert(key.clone(), tr.clone());
                tr
            };
            if key == target_key {
                target = tr;
            }
        }
        waits_c
            .lock()
            .unwrap()
            .push(start.elapsed().as_secs_f64() * 1000.0 + extra_scene_delay_ms as f64);
        Ok(TranslationOutput {
            translation: target,
            speaker: None,
        })
    });
    let t0 = Instant::now();
    let mut session = LiveSession::with_worker(
        SoakCapture {
            state: Arc::clone(&state),
        },
        SoakOcr {
            state: Arc::clone(&state),
        },
        SoakOverlay {
            state: Arc::clone(&state),
        },
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
        t0,
    );

    let mut now = t0;
    let mut all_metrics = Vec::with_capacity(loops);
    let mut scene_change_latencies_ms = Vec::new();
    let mut ocr_calls_per_scene = Vec::new();
    let mut palette_idx = 0usize;

    for loop_idx in 0..loops {
        let loop_start_renders = state.lock().unwrap().render_count;
        let mut loop_blinks_after_settle = 0usize;
        let mut loop_ghosts = 0usize;

        for seq in &manifest.sequences {
            let mut prev_expected: Vec<String> = Vec::new();
            for frame_spec in &seq.frames {
                palette_idx = (palette_idx + 1) % palettes.len();
                let ocr_before = state.lock().unwrap().ocr_calls;
                {
                    let mut st = state.lock().unwrap();
                    st.set_scene(palettes[palette_idx], frame_spec.regions.clone());
                    if inject_ghost
                        && frame_spec.expect_zero_ghosts_from_prev
                        && !prev_expected.is_empty()
                    {
                        st.inject_synthetic_ghost = Some(prev_expected[0].clone());
                    } else {
                        st.inject_synthetic_ghost = None;
                    }
                }

                let scene_start = now;
                if extra_scene_delay_ms > 0 {
                    now += Duration::from_millis(extra_scene_delay_ms);
                }

                // Settle phase: deterministic ticks with zero wall-clock sleeps.
                for _ in 0..45 {
                    state.lock().unwrap().toggle_pulse();
                    session.step_once(now);
                    let spin_deadline = Instant::now() + Duration::from_secs(5);
                    while !session.is_idle() {
                        assert!(
                            Instant::now() < spin_deadline,
                            "translation worker did not respond within 5s"
                        );
                        std::thread::yield_now();
                        session.step_once(now);
                    }
                    now += Duration::from_millis(150);
                    std::thread::yield_now();
                    let current: Vec<String> = state
                        .lock()
                        .unwrap()
                        .active_items
                        .iter()
                        .map(|i| i.trans.clone())
                        .collect();
                    let count_ok = current.len() == frame_spec.expected_count;
                    let contains_ok = frame_spec
                        .expected_contains
                        .iter()
                        .all(|e| current.iter().any(|c| c == e));
                    let no_ghosts = !frame_spec.expect_zero_ghosts_from_prev
                        || prev_expected
                            .iter()
                            .all(|old| !current.iter().any(|c| c == old));
                    if count_ok && contains_ok && no_ghosts {
                        break;
                    }
                }
                let settle_ms = now.duration_since(scene_start).as_secs_f64() * 1000.0;
                scene_change_latencies_ms.push(settle_ms);
                let ocr_after = state.lock().unwrap().ocr_calls;
                ocr_calls_per_scene.push(ocr_after.saturating_sub(ocr_before));

                // Post-settle hold: 3 static ticks must produce zero blinks.
                let hides_before = state.lock().unwrap().hide_count;
                for _ in 0..3 {
                    session.step_once(now);
                    now += Duration::from_millis(150);
                }
                let hides_after = state.lock().unwrap().hide_count;
                loop_blinks_after_settle += hides_after.saturating_sub(hides_before);

                let st = state.lock().unwrap();
                let mut active: Vec<String> =
                    st.active_items.iter().map(|i| i.trans.clone()).collect();
                if let Some(ref ghost) = st.inject_synthetic_ghost {
                    active.push(ghost.clone());
                }
                if frame_spec.expect_zero_ghosts_from_prev {
                    for old in &prev_expected {
                        if active.iter().any(|a| a == old) {
                            loop_ghosts += 1;
                        }
                    }
                }
                prev_expected = frame_spec.expected_contains.clone();
                let _ = &seq.id;
            }
        }

        let loop_end_renders = state.lock().unwrap().render_count;
        all_metrics.push(LoopMetrics {
            loop_idx,
            renders: loop_end_renders.saturating_sub(loop_start_renders),
            blinks_after_settle: loop_blinks_after_settle,
            surviving_ghosts: loop_ghosts,
        });
    }

    session.shutdown();

    let total_ghosts: usize = all_metrics.iter().map(|m| m.surviving_ghosts).sum();
    let total_blinks: usize = all_metrics.iter().map(|m| m.blinks_after_settle).sum();
    if total_ghosts > 0 || total_blinks > 0 {
        return Err(format!(
            "soak regression: total_ghosts={} total_blinks={}",
            total_ghosts, total_blinks
        ));
    }

    let waits = queue_waits_ms.lock().unwrap().clone();
    let req_total = *total_reqs.lock().unwrap();
    let hits_total = *cache_hits.lock().unwrap();
    let mean_ocr = if ocr_calls_per_scene.is_empty() {
        0.0
    } else {
        ocr_calls_per_scene.iter().sum::<usize>() as f64 / ocr_calls_per_scene.len() as f64
    };
    let report = LatencyReport {
        scene_change_p50_ms: percentile_ms(&scene_change_latencies_ms, 0.50),
        scene_change_p95_ms: percentile_ms(&scene_change_latencies_ms, 0.95),
        queue_wait_p50_ms: percentile_ms(&waits, 0.50),
        queue_wait_p95_ms: percentile_ms(&waits, 0.95),
        cache_hit_rate: if req_total == 0 {
            0.0
        } else {
            hits_total as f64 / req_total as f64
        },
        ocr_calls_per_settled_scene: mean_ocr,
    };
    Ok((all_metrics, report))
}

#[test]
fn twenty_loop_replay_soak_has_zero_ghosts_and_zero_blinks_after_settle() {
    let (metrics, report) = run_soak(20, false, 0).expect("20-loop soak must pass cleanly");
    assert_eq!(metrics.len(), 20);
    for m in &metrics {
        println!(
            "soak loop={:02} renders={} blinks_after_settle={} surviving_ghosts={}",
            m.loop_idx + 1,
            m.renders,
            m.blinks_after_settle,
            m.surviving_ghosts
        );
        assert_eq!(m.blinks_after_settle, 0);
        assert_eq!(m.surviving_ghosts, 0);
        assert!(m.renders > 0);
    }
    println!(
        "latency_report: scene_change_p50_ms={:.1} scene_change_p95_ms={:.1} queue_wait_p50_ms={:.3} queue_wait_p95_ms={:.3} cache_hit_rate={:.3} ocr_calls_per_settled_scene={:.2}",
        report.scene_change_p50_ms,
        report.scene_change_p95_ms,
        report.queue_wait_p50_ms,
        report.queue_wait_p95_ms,
        report.cache_hit_rate,
        report.ocr_calls_per_settled_scene
    );
    assert!(report.scene_change_p50_ms > 0.0);
    assert!(report.scene_change_p95_ms >= report.scene_change_p50_ms);
    assert!(report.cache_hit_rate > 0.5);
    assert!(report.ocr_calls_per_settled_scene >= 1.0);
}

#[test]
fn known_delay_fixture_produces_expected_scene_change_latency() {
    let (_, base_report) = run_soak(1, false, 0).expect("baseline 1-loop soak");
    let (_, delayed_report) = run_soak(1, false, 450).expect("delayed 1-loop soak");
    let delta_p50 = delayed_report.scene_change_p50_ms - base_report.scene_change_p50_ms;
    let delta_p95 = delayed_report.scene_change_p95_ms - base_report.scene_change_p95_ms;
    println!(
        "known_delay_check: base_p50={:.1}ms delayed_p50={:.1}ms delta_p50={:.1}ms delta_p95={:.1}ms",
        base_report.scene_change_p50_ms,
        delayed_report.scene_change_p50_ms,
        delta_p50,
        delta_p95
    );
    assert!(
        (delta_p50 - 450.0).abs() <= 150.0,
        "expected p50 delta near 450ms, got {:.1}ms",
        delta_p50
    );
    assert!(
        (delta_p95 - 450.0).abs() <= 150.0,
        "expected p95 delta near 450ms, got {:.1}ms",
        delta_p95
    );
}

#[test]
fn synthetic_ghost_regression_fails_soak() {
    let err = run_soak(2, true, 0).expect_err("synthetic ghost must fail soak");
    assert!(
        err.contains("total_ghosts="),
        "expected ghost failure message, got: {}",
        err
    );
}
