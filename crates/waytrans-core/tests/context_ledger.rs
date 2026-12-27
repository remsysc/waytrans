use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use waytrans_core::context::Role;
use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::{
    CaptureTrust, Frame, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, Rect, Result,
    ScreenCapture,
};

#[derive(Clone)]
struct SceneRegion {
    rect: Rect,
    text: String,
}

struct MockState {
    bg: [u8; 3],
    regions: Vec<SceneRegion>,
    rendered: Vec<String>,
}

impl MockState {
    fn frame(&self) -> Frame {
        let w = 1280u32;
        let h = 720u32;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&self.bg);
        }
        for r in &self.regions {
            for y in (r.rect.top.max(0) as usize)..(r.rect.bottom.min(h as i32) as usize) {
                for x in (r.rect.left.max(0) as usize)..(r.rect.right.min(w as i32) as usize) {
                    if (x + y) % 3 == 0 {
                        let idx = (y * w as usize + x) * 3;
                        rgb[idx] = 240;
                        rgb[idx + 1] = 242;
                        rgb[idx + 2] = 248;
                    }
                }
            }
        }
        Frame {
            width: w,
            height: h,
            rgb,
        }
    }
}

struct MockCap(Arc<Mutex<MockState>>);
impl ScreenCapture for MockCap {
    fn capture(&mut self) -> Result<Frame> {
        Ok(self.0.lock().unwrap().frame())
    }
    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        (0, 0, 1280, 720)
    }
    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        (0, 0, 1280, 720)
    }
    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }
}

struct MockOcr(Arc<Mutex<MockState>>);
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
        let st = self.0.lock().unwrap();
        Ok(st
            .regions
            .iter()
            .map(|r| OcrLine {
                text: r.text.clone(),
                left: r.rect.left,
                top: r.rect.top,
                width: r.rect.width(),
                height: r.rect.height(),
                conf: 95.0,
            })
            .collect())
    }
}

struct MockOverlay(Arc<Mutex<MockState>>);
impl OverlayRenderer for MockOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        _scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let mut st = self.0.lock().unwrap();
        st.rendered = items.iter().map(|i| i.trans.clone()).collect();
        Ok(items
            .iter()
            .map(|i| Rect::from_xywh(i.pos_x, i.pos_y, i.max_width.max(40), i.est_height.max(20)))
            .collect())
    }
    fn set_visible(&mut self, _visible: bool) -> Result<()> {
        Ok(())
    }
}

#[test]
fn live_session_ledger_keeps_speaker_turns_across_scene_cuts() {
    let state = Arc::new(Mutex::new(MockState {
        bg: [20, 24, 36],
        regions: vec![
            SceneRegion {
                rect: Rect::from_xywh(120, 480, 220, 36),
                text: "花村 陽介".into(),
            },
            SceneRegion {
                rect: Rect::from_xywh(120, 540, 720, 72),
                text: "どうなってんだ一体…？".into(),
            },
        ],
        rendered: Vec::new(),
    }));
    let worker = TranslationWorker::spawn_with_fn(|req| {
        req.context_blocks
            .iter()
            .map(|b| format!("EN:{}", b.combined_text.trim()))
            .collect()
    });
    let t0 = Instant::now();
    let mut session = LiveSession::with_worker(
        MockCap(Arc::clone(&state)),
        MockOcr(Arc::clone(&state)),
        MockOverlay(Arc::clone(&state)),
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
        t0,
    );

    let mut now = t0;
    for _ in 0..30 {
        session.tick(now);
        now += Duration::from_millis(150);
        std::thread::yield_now();
        if session.context_store().len() >= 2 {
            break;
        }
    }
    assert!(
        session
            .context_store()
            .turns()
            .iter()
            .any(|t| t.role == Role::Speaker && t.source.contains("花村")),
        "speaker turn must be recorded in ledger: {:?}",
        session.context_store().turns()
    );
    assert!(
        session
            .context_store()
            .turns()
            .iter()
            .any(|t| t.source.contains("どうなってんだ")),
        "scene 1 dialogue must be recorded in ledger"
    );

    // Advance to scene 2.
    {
        let mut st = state.lock().unwrap();
        st.bg = [48, 30, 44];
        st.regions = vec![SceneRegion {
            rect: Rect::from_xywh(160, 560, 760, 72),
            text: "雪子に連絡をしよう。".into(),
        }];
    }
    for _ in 0..30 {
        session.tick(now);
        now += Duration::from_millis(150);
        std::thread::yield_now();
        if session
            .context_store()
            .turns()
            .iter()
            .any(|t| t.source.contains("雪子に連絡"))
        {
            break;
        }
    }

    let turns = session.context_store().turns();
    assert!(
        turns.iter().any(|t| t.source.contains("どうなってんだ")),
        "first-scene turn must survive scene cut in ledger: {:?}",
        turns
    );
    assert!(
        turns.iter().any(|t| t.source.contains("雪子に連絡")),
        "second-scene turn must be appended to ledger: {:?}",
        turns
    );
    session.shutdown();
}

#[test]
fn stale_response_discarded_by_scene_gen_never_enters_ledger() {
    let state = Arc::new(Mutex::new(MockState {
        bg: [20, 24, 36],
        regions: vec![SceneRegion {
            rect: Rect::from_xywh(120, 540, 680, 72),
            text: "古いシーンのセリフ".into(),
        }],
        rendered: Vec::new(),
    }));
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let worker = TranslationWorker::spawn_with_fn(move |req| {
        if req
            .context_blocks
            .iter()
            .any(|b| b.combined_text.contains("古いシーン"))
        {
            let _ = gate_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(400));
        }
        req.context_blocks
            .iter()
            .map(|b| format!("EN:{}", b.combined_text.trim()))
            .collect()
    });

    let t0 = Instant::now();
    let mut session = LiveSession::with_worker(
        MockCap(Arc::clone(&state)),
        MockOcr(Arc::clone(&state)),
        MockOverlay(Arc::clone(&state)),
        worker,
        None,
        LiveSessionConfig::new("ja", "en", 11, Duration::from_millis(120)),
        t0,
    );

    let mut now = t0;
    // Trigger scene 1 request (blocked in worker).
    for _ in 0..4 {
        session.tick(now);
        now += Duration::from_millis(150);
    }
    // Pause and resume advances scene_gen so the in-flight scene 1 response becomes stale.
    session.set_paused(true);
    {
        let mut st = state.lock().unwrap();
        st.bg = [40, 48, 28];
        st.regions = vec![SceneRegion {
            rect: Rect::from_xywh(120, 540, 680, 72),
            text: "新しいシーンのセリフ".into(),
        }];
    }
    let _ = gate_tx.send(());
    session.set_paused(false);

    for _ in 0..20 {
        session.tick(now);
        now += Duration::from_millis(150);
        std::thread::yield_now();
        if session
            .context_store()
            .turns()
            .iter()
            .any(|t| t.source.contains("新しいシーン"))
        {
            break;
        }
    }

    let turns = session.context_store().turns();
    assert!(
        !turns.iter().any(|t| t.source.contains("古いシーン")),
        "stale discarded response must never enter ledger: {:?}",
        turns
    );
    assert!(
        turns.iter().any(|t| t.source.contains("新しいシーン")),
        "new scene turn must enter ledger: {:?}",
        turns
    );
    session.shutdown();
}
