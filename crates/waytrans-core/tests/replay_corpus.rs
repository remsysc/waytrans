use std::path::{Path, PathBuf};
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
    schema_version: u32,
    sequences: Vec<ReplaySequence>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplaySequence {
    id: String,
    category: String,
    frames: Vec<ReplayFrameSpec>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReplayFrameSpec {
    png: String,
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
    #[allow(dead_code)]
    role: String,
}

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn load_manifest(path: &Path) -> std::result::Result<ReplayManifest, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("read {:?}: {}", path, e))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse {:?}: {}", path, e))
}

fn read_png_dimensions(path: &Path) -> std::result::Result<(u32, u32), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("missing replay PNG {:?}: {}", path, e))?;
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return Err(format!("invalid PNG header for {:?}", path));
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if w == 0 || h == 0 {
        return Err(format!("empty PNG dimensions for {:?}", path));
    }
    Ok((w, h))
}

fn validate_manifest_pngs(
    manifest: &ReplayManifest,
    base_dir: &Path,
) -> std::result::Result<(), String> {
    for seq in &manifest.sequences {
        for frame in &seq.frames {
            let p = base_dir.join(&frame.png);
            read_png_dimensions(&p)?;
        }
    }
    Ok(())
}

struct ReplayState {
    width: u32,
    height: u32,
    bg_rgb: [u8; 3],
    pulse: u8,
    regions: Vec<ReplayRegion>,
    active_items: Vec<OverlayItem>,
    renders: Vec<Vec<String>>,
    visibility_events: Vec<bool>,
}

impl ReplayState {
    fn new(width: u32, height: u32, bg_rgb: [u8; 3], regions: Vec<ReplayRegion>) -> Self {
        Self {
            width,
            height,
            bg_rgb,
            pulse: 0,
            regions,
            active_items: Vec::new(),
            renders: Vec::new(),
            visibility_events: Vec::new(),
        }
    }

    fn set_scene(&mut self, bg_rgb: [u8; 3], regions: Vec<ReplayRegion>) {
        self.bg_rgb = bg_rgb;
        self.regions = regions;
    }

    fn build_frame(&self) -> Frame {
        let mut rgb = vec![0u8; (self.width * self.height * 3) as usize];
        let bg = [
            self.bg_rgb[0].saturating_add(self.pulse),
            self.bg_rgb[1].saturating_add(self.pulse),
            self.bg_rgb[2].saturating_add(self.pulse),
        ];
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&bg);
        }
        // Paint distinct high-contrast text-band strips inside each active region so diff/patch
        // signatures reflect actual region content.
        for (i, r) in self.regions.iter().enumerate() {
            let fg = [235u8.saturating_sub((i as u8) * 15), 240, 248];
            let x0 = r.x.clamp(0, self.width as i32 - 1) as usize;
            let x1 = (r.x + r.w).clamp(0, self.width as i32) as usize;
            let y0 = r.y.clamp(0, self.height as i32 - 1) as usize;
            let y1 = (r.y + r.h).clamp(0, self.height as i32) as usize;
            for y in (y0..y1).step_by(2) {
                for x in (x0..x1).step_by(3) {
                    let idx = (y * self.width as usize + x) * 3;
                    rgb[idx] = fg[0];
                    rgb[idx + 1] = fg[1];
                    rgb[idx + 2] = fg[2];
                }
            }
        }
        Frame {
            width: self.width,
            height: self.height,
            rgb,
        }
    }
}

struct ReplayCapture {
    state: Arc<Mutex<ReplayState>>,
}

impl ScreenCapture for ReplayCapture {
    fn capture(&mut self) -> Result<Frame> {
        let st = self.state.lock().unwrap();
        Ok(st.build_frame())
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

struct ReplayOcr {
    state: Arc<Mutex<ReplayState>>,
}

impl OcrEngine for ReplayOcr {
    fn read_lines(
        &self,
        _frame: &Frame,
        _mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let st = self.state.lock().unwrap();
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

struct ReplayOverlay {
    state: Arc<Mutex<ReplayState>>,
}

impl OverlayPresenter for ReplayOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.state.lock().unwrap();
        st.visibility_events.push(plan.visible);
        st.active_items = plan.items.clone();
        st.renders
            .push(plan.items.iter().map(|i| i.trans.clone()).collect());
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

#[test]
fn replay_manifest_covers_all_required_categories_and_validates_pngs() {
    let base = fixtures_dir();
    let manifest = load_manifest(&base.join("replay_sequences.json")).expect("load manifest");
    assert_eq!(manifest.schema_version, 1);

    for cat in [
        "choice_to_dialogue",
        "dialogue_to_dialogue",
        "scene_cut",
        "busy_photo_room",
    ] {
        assert!(
            manifest.sequences.iter().any(|s| s.category == cat),
            "replay manifest missing required category: {}",
            cat
        );
    }

    validate_manifest_pngs(&manifest, &base).expect("all referenced replay PNGs must exist");
}

#[test]
fn strict_validation_fails_when_referenced_png_is_missing() {
    let base = fixtures_dir();
    let mut manifest = load_manifest(&base.join("replay_sequences.json")).expect("load manifest");
    manifest.sequences[0].frames[0].png = "does_not_exist_missing_fixture.png".into();
    let err = validate_manifest_pngs(&manifest, &base)
        .expect_err("strict PNG validation must fail when a referenced PNG is missing");
    assert!(
        err.contains("missing replay PNG"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn replay_sequences_run_deterministically_through_live_session() {
    let base = fixtures_dir();
    let manifest = load_manifest(&base.join("replay_sequences.json")).expect("load manifest");
    validate_manifest_pngs(&manifest, &base).expect("valid PNGs");

    let palettes: [[u8; 3]; 4] = [[24, 30, 44], [52, 34, 48], [18, 50, 42], [68, 52, 30]];

    for seq in &manifest.sequences {
        let first = &seq.frames[0];
        let state = Arc::new(Mutex::new(ReplayState::new(
            1280,
            720,
            palettes[0],
            first.regions.clone(),
        )));
        let worker = TranslationWorker::spawn_with_fn(|req| {
            Ok(TranslationOutput {
                translation: format!("EN:{}", req.block.combined_text.trim()),
                speaker: None,
            })
        });
        let t0 = Instant::now();
        let mut session = LiveSession::with_worker(
            ReplayCapture {
                state: Arc::clone(&state),
            },
            ReplayOcr {
                state: Arc::clone(&state),
            },
            ReplayOverlay {
                state: Arc::clone(&state),
            },
            worker,
            None,
            LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
            t0,
        );

        let mut now = t0;
        let mut prev_expected: Vec<String> = Vec::new();
        for (frame_idx, frame_spec) in seq.frames.iter().enumerate() {
            if frame_idx > 0 {
                state.lock().unwrap().set_scene(
                    palettes[frame_idx % palettes.len()],
                    frame_spec.regions.clone(),
                );
            }

            for _ in 0..40 {
                state.lock().unwrap().pulse ^= 32;
                session.step_once(now);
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

            let active: Vec<String> = state
                .lock()
                .unwrap()
                .active_items
                .iter()
                .map(|i| i.trans.clone())
                .collect();
            assert_eq!(
                active.len(),
                frame_spec.expected_count,
                "seq={} frame={} expected {} items, got {:?}",
                seq.id,
                frame_idx,
                frame_spec.expected_count,
                active
            );
            for expected in &frame_spec.expected_contains {
                assert!(
                    active.iter().any(|a| a == expected),
                    "seq={} frame={} missing expected {:?} in {:?}",
                    seq.id,
                    frame_idx,
                    expected,
                    active
                );
            }
            if frame_spec.expect_zero_ghosts_from_prev {
                for old in &prev_expected {
                    assert!(
                        !active.iter().any(|a| a == old),
                        "seq={} frame={} surviving ghost {:?} in {:?}",
                        seq.id,
                        frame_idx,
                        old,
                        active
                    );
                }
            }
            prev_expected = frame_spec.expected_contains.clone();
        }
        session.shutdown();
    }
}
