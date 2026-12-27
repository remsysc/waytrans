use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::runtime::{LiveSession, LiveSessionConfig, TranslationOutput, TranslationWorker};
use waytrans_core::types::{
    CaptureTrust, Frame, OcrEngine, OcrLine, OverlayPresenter, Rect, RenderPlan, Result,
    ScreenCapture,
};

struct SwitchableScene {
    frame: Frame,
    lines: Vec<OcrLine>,
    renders: Vec<Vec<String>>,
}

struct MockCapture {
    shared: Arc<Mutex<SwitchableScene>>,
}

impl ScreenCapture for MockCapture {
    fn capture(&mut self) -> Result<Frame> {
        Ok(self.shared.lock().unwrap().frame.clone())
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let st = self.shared.lock().unwrap();
        (0, 0, st.frame.width, st.frame.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        self.scan_geometry()
    }

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }
}

struct MockOcr {
    shared: Arc<Mutex<SwitchableScene>>,
}

impl OcrEngine for MockOcr {
    fn read_lines(
        &self,
        _frame: &Frame,
        _mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        Ok(self.shared.lock().unwrap().lines.clone())
    }
}

struct RecordingOverlay {
    shared: Arc<Mutex<SwitchableScene>>,
}

impl OverlayPresenter for RecordingOverlay {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>> {
        let mut st = self.shared.lock().unwrap();
        st.renders
            .push(plan.items.iter().map(|i| i.trans.clone()).collect());
        Ok(Vec::new())
    }
}

fn solid_frame(w: u32, h: u32, rgb: [u8; 3]) -> Frame {
    let mut buf = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..(w * h) {
        buf.extend_from_slice(&rgb);
    }
    Frame::new(w, h, buf)
}

/// Reproduces Head-of-Line (HoL) blocking in `TranslationWorker`:
/// When Scene 1's translation is slow (e.g., 1500ms network/LLM stall) and the user
/// advances to Scene 2 (which translates in 20ms), Scene 2 must NOT wait behind
/// the stale Scene 1 request.
#[test]
fn advancing_to_new_scene_is_not_head_of_line_blocked_by_stale_slow_translation() {
    let scene1_text = "最初の長いセリフです。ネットワークが遅い。";
    let scene2_text = "次のセリフに進みました。";

    let shared = Arc::new(Mutex::new(SwitchableScene {
        frame: solid_frame(1280, 720, [24, 24, 30]),
        lines: vec![OcrLine {
            text: scene1_text.to_string(),
            left: 120,
            top: 520,
            width: 720,
            height: 44,
            conf: 95.0,
        }],
        renders: Vec::new(),
    }));

    let worker = TranslationWorker::spawn_with_fn(move |req| {
        let is_slow = req
            .context_blocks
            .iter()
            .any(|b| b.combined_text.contains("最初の長いセリフ"));
        if is_slow {
            std::thread::sleep(Duration::from_millis(1500));
            Ok(TranslationOutput {
                translation: "Stale slow line".to_string(),
                speaker: None,
            })
        } else {
            std::thread::sleep(Duration::from_millis(20));
            let translation = if req.block.combined_text.contains("次のセリフ") {
                "Fast next line".to_string()
            } else {
                format!("EN:{}", req.block.combined_text.trim())
            };
            Ok(TranslationOutput {
                translation,
                speaker: None,
            })
        }
    });

    let config = LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(25))
        .with_smart_vn_pipeline(1);
    let mut session = LiveSession::with_worker(
        MockCapture {
            shared: Arc::clone(&shared),
        },
        MockOcr {
            shared: Arc::clone(&shared),
        },
        RecordingOverlay {
            shared: Arc::clone(&shared),
        },
        worker,
        None,
        config,
        Instant::now(),
    );

    // Tick 1: Scene 1 enters OCR and submits slow (1500ms) translation request.
    let _ = session.step_once(Instant::now());
    std::thread::sleep(Duration::from_millis(40));

    // User clicks to Scene 2 while Scene 1's slow translation is still in flight.
    {
        let mut st = shared.lock().unwrap();
        st.frame = solid_frame(1280, 720, [90, 90, 110]);
        st.lines = vec![OcrLine {
            text: scene2_text.to_string(),
            left: 120,
            top: 520,
            width: 600,
            height: 44,
            conf: 95.0,
        }];
    }

    let switch_started = Instant::now();
    let mut scene2_rendered_at: Option<Duration> = None;
    while switch_started.elapsed() < Duration::from_millis(2000) {
        let _ = session.step_once(Instant::now());
        if shared
            .lock()
            .unwrap()
            .renders
            .iter()
            .any(|r| r.iter().any(|t| t == "Fast next line"))
        {
            scene2_rendered_at = Some(switch_started.elapsed());
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    session.shutdown();

    let elapsed = scene2_rendered_at.expect("Scene 2 translation never rendered");
    println!(
        "Scene 2 rendered in {} ms after advancing during 1500ms stale translation",
        elapsed.as_millis()
    );
    assert!(
        elapsed < Duration::from_millis(350),
        "Scene 2 was head-of-line blocked for {} ms by stale Scene 1 translation (expected < 350 ms)",
        elapsed.as_millis()
    );
}
