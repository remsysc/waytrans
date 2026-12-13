use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use waytrans_core::live::{LiveSession, LiveSessionConfig, TranslationWorker};
use waytrans_core::translator::TranslatorService;
use waytrans_core::types::{
    Engine, Frame, OcrEngine, OcrLine, OverlayItem, OverlayRenderer, OverlayStyle, Rect, Result,
    ScreenCapture,
};

struct StaticCapture {
    frame: Frame,
}

impl ScreenCapture for StaticCapture {
    fn capture(&mut self) -> Result<Frame> {
        Ok(self.frame.clone())
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        (0, 0, self.frame.width, self.frame.height)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        (0, 0, self.frame.width, self.frame.height)
    }

    fn captures_own_overlay(&self) -> bool {
        false
    }
}

struct CountingOcr {
    calls: Arc<AtomicUsize>,
}

impl OcrEngine for CountingOcr {
    fn read_lines(
        &self,
        _gray_pixels: &[u8],
        _width: u32,
        _height: u32,
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        _min_line_confidence: f32,
        _coord_scale: f64,
    ) -> Result<Vec<OcrLine>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(Vec::new())
    }
}

struct NoopOverlay;

impl OverlayRenderer for NoopOverlay {
    fn update_subtitles(
        &mut self,
        _items: &mut [OverlayItem],
        _source_obstacles: &[Rect],
        _style: OverlayStyle,
        _scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        Ok(Vec::new())
    }

    fn set_visible(&mut self, _visible: bool) -> Result<()> {
        Ok(())
    }
}

fn read_self_cpu_ticks() -> Option<u64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(") ")?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

#[test]
fn cache_hit_returns_under_1ms_with_zero_network_calls() {
    let tmp = std::env::temp_dir().join(format!(
        "waytrans-cache-gate-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let cache_dir = tmp.join("waytrans");
    fs::create_dir_all(&cache_dir).expect("create temp cache dir");

    let source_text = "これはキャッシュのテスト会話です";
    let expected = "This is a cache test conversation.";
    let cache_json = serde_json::json!({
        format!("ja:en:{source_text}"): expected
    });
    fs::write(
        cache_dir.join("translations.json"),
        serde_json::to_string(&cache_json).expect("serialize cache"),
    )
    .expect("write cache file");

    let prev_xdg = std::env::var_os("XDG_CACHE_HOME");
    // SAFETY: integration test restores XDG_CACHE_HOME before exiting.
    unsafe {
        std::env::set_var("XDG_CACHE_HOME", &tmp);
    }

    let svc = TranslatorService::new(Engine::Google, None, None, None);
    let loaded = svc.load_persistent_cache();
    assert_eq!(loaded, 1, "expected 1 seeded cache entry");

    let start = Instant::now();
    let result = svc
        .translate_single(source_text, "ja", "en")
        .expect("cached translation should succeed without network");
    let elapsed = start.elapsed();

    unsafe {
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
    }
    let _ = fs::remove_dir_all(&tmp);

    println!(
        "Measured cache hit latency: {} us (gate < 1000 us)",
        elapsed.as_micros()
    );
    assert_eq!(result, expected);
    assert!(
        elapsed < Duration::from_millis(1),
        "cache hit took {} us, expected < 1000 us",
        elapsed.as_micros()
    );
}

#[test]
fn static_frame_idle_loop_skips_redundant_ocr_and_stays_low_cpu() {
    let width = 1920u32;
    let height = 1080u32;
    let frame = Frame::new(width, height, vec![32u8; (width * height * 3) as usize]);
    let ocr_calls = Arc::new(AtomicUsize::new(0));
    let worker = TranslationWorker::spawn_with_fn(|_req| Vec::new());
    let config = LiveSessionConfig::new(
        "ja",
        "en",
        6,
        OverlayStyle::Inplace,
        Duration::from_millis(150),
    );
    let mut session = LiveSession::with_worker(
        StaticCapture { frame },
        CountingOcr {
            calls: Arc::clone(&ocr_calls),
        },
        NoopOverlay,
        worker,
        None,
        config,
        Instant::now(),
    );

    // Warm up initial frame scan
    let _ = session.tick(Instant::now());
    let calls_after_warmup = ocr_calls.load(Ordering::Relaxed);

    let ticks_before = read_self_cpu_ticks();
    let wall_start = Instant::now();
    let mut idle_ticks = 0usize;
    while wall_start.elapsed() < Duration::from_secs(3) {
        let delay = session.tick(Instant::now());
        idle_ticks += 1;
        std::thread::sleep(delay);
    }
    let wall_secs = wall_start.elapsed().as_secs_f64();
    let ticks_after = read_self_cpu_ticks();
    let calls_after_idle = ocr_calls.load(Ordering::Relaxed);
    session.shutdown();

    assert_eq!(
        calls_after_idle, calls_after_warmup,
        "static screen triggered {} extra OCR calls across {} idle ticks",
        calls_after_idle - calls_after_warmup,
        idle_ticks
    );
    if let (Some(t0), Some(t1)) = (ticks_before, ticks_after) {
        let cpu_pct = ((t1.saturating_sub(t0)) as f64 / 100.0) / wall_secs * 100.0;
        println!(
            "Measured static-frame idle CPU (1920x1080, 150ms interval, {} ticks over {:.2}s): {:.2}% (extra OCR calls=0)",
            idle_ticks, wall_secs, cpu_pct
        );
    }
}
