mod tray;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use tracing::info;
use waytrans_core::diff::{sample_background_patch, sample_text_block_style};
use waytrans_core::layout::compute_smart_placement;
use waytrans_core::live::{LiveSession, LiveSessionConfig, TextPipeSession};
use waytrans_core::translator::{
    detect_local_ollama_model, find_profile_for_windows, unload_local_ollama_model,
    TranslatorService,
};
use waytrans_core::{
    load_appearance_config, AppearanceOverrides, ContrastMode, DialogueBlock, Engine, Frame,
    MaskMode, OverlayAppearance, OverlayItem, OverlayRenderer, ScreenCapture,
};
use waytrans_ocr::{
    read_blocks_from_frame, setup_japanese_models, setup_onnx_models, DynamicOcr, OcrBackendKind,
};

#[cfg(target_os = "linux")]
use waytrans_wayland::{
    check_slurp_dependency, copy_to_clipboard, get_active_monitor_geometry,
    get_monitor_for_point, get_open_window_identities, notify_fallback, select_region_slurp,
    CaptureBackendPreference, GrimCapture, WaylandCapture, WaylandLayerOverlay,
};

#[cfg(target_os = "windows")]
use waytrans_windows::{
    copy_to_clipboard, get_active_monitor_geometry, get_open_window_identities, notify_fallback,
    signal_stop_live, WindowsCapture, WindowsLiveInstance, WindowsOverlay,
};

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliZone {
    All,
    Bottom,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliStyle {
    Above,
    Inplace,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum CliEngine {
    Auto,
    Google,
    Openai,
    Gemini,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliCaptureBackend {
    Auto,
    Portal,
    Grim,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliInputMode {
    Vision,
    Clipboard,
    Stdin,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliContrast {
    Auto,
    High,
    Light,
    Dark,
}

impl From<CliContrast> for ContrastMode {
    fn from(c: CliContrast) -> Self {
        match c {
            CliContrast::Auto => ContrastMode::Auto,
            CliContrast::High => ContrastMode::High,
            CliContrast::Light => ContrastMode::Light,
            CliContrast::Dark => ContrastMode::Dark,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliOcrEngine {
    Auto,
    Tesseract,
    Onnx,
    Meiki,
}

impl From<CliOcrEngine> for OcrBackendKind {
    fn from(e: CliOcrEngine) -> Self {
        match e {
            CliOcrEngine::Auto => OcrBackendKind::Auto,
            CliOcrEngine::Tesseract => OcrBackendKind::Tesseract,
            CliOcrEngine::Onnx => OcrBackendKind::Onnx,
            CliOcrEngine::Meiki => OcrBackendKind::Meiki,
        }
    }
}

#[cfg(target_os = "linux")]
impl From<CliCaptureBackend> for CaptureBackendPreference {
    fn from(b: CliCaptureBackend) -> Self {
        match b {
            CliCaptureBackend::Auto => CaptureBackendPreference::Auto,
            CliCaptureBackend::Portal => CaptureBackendPreference::Portal,
            CliCaptureBackend::Grim => CaptureBackendPreference::Grim,
        }
    }
}


fn resolve_engine_and_model(
    cli_engine: CliEngine,
    api_url: Option<String>,
    model: Option<String>,
) -> (Engine, Option<String>, Option<String>) {
    match cli_engine {
        CliEngine::Google => (Engine::Google, api_url, model),
        CliEngine::Openai => (Engine::OpenAi, api_url, model),
        CliEngine::Gemini => (Engine::Gemini, api_url, model),
        CliEngine::Auto => {
            if api_url.is_some() {
                (Engine::OpenAi, api_url, model)
            } else if let Some(found) = detect_local_ollama_model(model.as_deref()) {
                (
                    Engine::OpenAi,
                    Some("http://127.0.0.1:11434/v1/chat/completions".to_string()),
                    Some(found),
                )
            } else {
                (Engine::Google, api_url, model)
            }
        }
    }
}

const VERSION_STR: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("WAYTRANS_BUILD_ID"),
    ")"
);

#[derive(Parser, Debug)]
#[command(
    name = "waytrans",
    version = VERSION_STR,
    disable_version_flag = true,
    about = "Instant in-place screen OCR translator for Wayland & cross-platform desktops"
)]
struct Args {
    /// Source language for OCR and translation
    #[arg(short = 's', long, default_value = "ja")]
    source: String,

    /// Target language for translation
    #[arg(short = 't', long, default_value = "en")]
    target: String,

    /// Overlay duration in seconds before auto-dismiss (0 = stay until Ctrl-C)
    #[arg(long, default_value_t = 10)]
    timeout: u64,

    /// Tesseract Page Segmentation Mode (0-13)
    #[arg(long, default_value_t = 6)]
    psm: i32,

    /// Disable in-place floating overlay (desktop notification only)
    #[arg(long)]
    no_overlay: bool,

    /// Disable copying translation to clipboard
    #[arg(long)]
    no_clipboard: bool,

    /// Send a desktop notification in addition to the on-screen overlay
    #[arg(long)]
    notify: bool,

    /// Toggle dynamic live translation mode on or off
    #[arg(short = 'l', long)]
    live: bool,

    /// Polling interval in seconds for live translation (min 0.05)
    #[arg(long, default_value_t = 0.05)]
    interval: f64,

    /// Enable full-screen HUD mode without region selection
    #[arg(long, default_value_t = true)]
    fullscreen: bool,

    /// Use interactive region selection instead of fullscreen mode
    #[arg(long)]
    region: bool,

    /// Screen scan zone in live mode
    #[arg(long, value_enum, default_value_t = CliZone::All)]
    zone: CliZone,

    /// Live overlay placement style

    #[arg(
        long,
        env = "WAYTRANS_ENGINE",
        value_enum,
        default_value_t = CliEngine::Auto,
        help = "Translation engine ('auto', 'google', 'openai', or 'gemini')"
    )]
    engine: CliEngine,

    /// OpenAI-compatible /v1/chat/completions URL
    #[arg(long, env = "WAYTRANS_API_URL")]
    api_url: Option<String>,

    #[arg(long, env = "WAYTRANS_MODEL")]
    model: Option<String>,

    #[arg(
        long,
        env = "WAYTRANS_FONT_FAMILY",
        help = "Subtitle font family name for overlay rendering"
    )]
    font_family: Option<String>,

    #[arg(
        long,
        env = "WAYTRANS_FONT_SCALE",
        help = "Subtitle font size multiplier (0.5 to 2.5)"
    )]
    font_scale: Option<f32>,

    #[arg(
        long,
        env = "WAYTRANS_OUTLINE_COLOR",
        help = "Subtitle outline color in #RRGGBB or #RRGGBBAA hex"
    )]
    outline_color: Option<String>,

    #[arg(
        long,
        env = "WAYTRANS_CONTRAST",
        value_enum,
        help = "Subtitle contrast mode ('auto', 'high', 'light', or 'dark')"
    )]
    contrast: Option<CliContrast>,

    #[arg(
        long,
        env = "WAYTRANS_CONFIG",
        help = "Path to JSON appearance config file (default: ~/.config/waytrans/config.json)"
    )]
    config: Option<PathBuf>,

    #[arg(
        long,
        env = "WAYTRANS_PROFILE",
        help = "Glossary profile name loaded from ~/.config/waytrans/profiles/<name>.json"
    )]
    profile: Option<String>,

    #[arg(
        long,
        env = "WAYTRANS_CAPTURE_BACKEND",
        value_enum,
        default_value_t = CliCaptureBackend::Auto,
        help = "Wayland live capture backend ('auto', 'portal', or 'grim')"
    )]
    capture_backend: CliCaptureBackend,

    #[arg(
        long,
        env = "WAYTRANS_INPUT",
        value_enum,
        default_value_t = CliInputMode::Vision,
        help = "Live input source ('vision', 'clipboard' for Ren'Py/hookers, or 'stdin' pipe)"
    )]
    input: CliInputMode,

    #[arg(
        long,
        default_value_t = 2,
        help = "Quiet frames required before OCR runs on overlay-excluded vision capture (0 disables)"
    )]
    settle_frames: u32,

    #[arg(
        long,
        env = "WAYTRANS_OCR_ENGINE",
        value_enum,
        default_value_t = CliOcrEngine::Auto,
        help = "OCR backend engine ('auto', 'meiki', 'onnx', or 'tesseract')"
    )]
    ocr_engine: CliOcrEngine,

    #[arg(
        long,
        env = "WAYTRANS_ONNX_MODEL_DIR",
        help = "Directory containing ONNX OCR models (det.onnx, rec.onnx, dict.txt)"
    )]
    onnx_model_dir: Option<PathBuf>,

    /// Disable system tray icon in live mode
    #[arg(long)]
    no_tray: bool,

    /// Stop any currently running live translation session
    #[arg(long)]
    stop_live: bool,

    /// Download OCR models for the selected --ocr-engine (Tesseract tessdata or ONNX det/rec/dict)
    #[arg(long)]
    setup_models: bool,

    /// Enable verbose debug logging
    #[arg(short = 'V', long)]
    verbose: bool,

    /// Print version
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    version: Option<bool>,
}

fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("waytrans")
}

fn pid_file_path() -> PathBuf {
    let dir = cache_dir();
    let _ = fs::create_dir_all(&dir);
    dir.join("live.pid")
}

fn lock_file_path() -> PathBuf {
    let dir = cache_dir();
    let _ = fs::create_dir_all(&dir);
    dir.join("live.pid.lock")
}

#[cfg(target_os = "linux")]
struct LiveLock {
    file: File,
}

#[cfg(target_os = "linux")]
impl Drop for LiveLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(target_os = "linux")]
fn acquire_live_lock() -> Option<LiveLock> {
    use std::os::unix::io::AsRawFd;
    let path = lock_file_path();
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return None;
    }
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = write!(file, "{}", std::process::id());
    let _ = file.flush();
    Some(LiveLock { file })
}

#[cfg(target_os = "linux")]
fn read_pid_from(path: &PathBuf) -> Option<i32> {
    let mut s = String::new();
    File::open(path).ok()?.read_to_string(&mut s).ok()?;
    let pid: i32 = s.trim().parse().ok()?;
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    if alive {
        Some(pid)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn stop_live() -> bool {
    let pid_path = pid_file_path();
    let lock_path = lock_file_path();
    let pid = read_pid_from(&pid_path).or_else(|| read_pid_from(&lock_path));
    let Some(pid) = pid else {
        let _ = fs::remove_file(&pid_path);
        return false;
    };
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(&pid_path);
    notify_fallback("Live HUD Mode", "🛑 Live translation disabled.", "waytrans");
    true
}

#[cfg(target_os = "linux")]
fn tool_available(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file()))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn run_text_pipe_loop(args: &Args, pid_path: &PathBuf) -> i32 {
    let appearance = match resolve_overlay_appearance(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Appearance config error: {e}");
            notify_fallback("Config Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(pid_path);
            return 1;
        }
    };

    let (_mon_x, _mon_y, mon_w, mon_h) = get_active_monitor_geometry();
        let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let engine_desc = match (&engine, &resolved_model) {
        (Engine::OpenAi, Some(m)) => format!("ollama:{m}"),
        _ => engine.as_str().to_string(),
    };
    let input_desc = match args.input {
        CliInputMode::Clipboard => "clipboard (zero-OCR)",
        CliInputMode::Stdin => "stdin pipe (zero-OCR)",
        CliInputMode::Vision => "vision",
    };
    info!("Live capture backend: text-pipe ({input_desc}, captures_own_overlay=false)");

    let calibrated_box: Option<waytrans_core::Rect> = if args.region {
        if let Err(e) = check_slurp_dependency() {
            notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(pid_path);
            return 1;
        }
        notify_fallback("Live Mode", "Select region to watch...", "waytrans");
        match select_region_slurp("#a6e3a1", "#1e1e2e66") {
            Ok(Some((rx, ry, rw, rh))) => {
                if rw < 25 || rh < 15 {
                    notify_fallback("Live Mode", "Selected region was too small.", "waytrans");
                    let _ = fs::remove_file(pid_path);
                    return 0;
                }
                let local_x = rx - _mon_x;
                let local_y = ry - _mon_y;
                Some(waytrans_core::Rect::from_xywh(
                    local_x,
                    local_y,
                    rw as i32,
                    rh as i32,
                ))
            }
            Ok(None) => {
                println!("Selection cancelled.");
                let _ = fs::remove_file(pid_path);
                return 0;
            }
            Err(e) => {
                notify_fallback("Capture Error", &e.to_string(), "waytrans");
                let _ = fs::remove_file(pid_path);
                return 1;
            }
        }
    } else {
        None
    };

    let overlay = match WaylandLayerOverlay::new(mon_w, mon_h, appearance) {
        Ok(o) => o,
        Err(e) => {
            notify_fallback("Overlay Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(pid_path);
            return 1;
        }
    };

    notify_fallback(
        "Game HUD Mode Active",
        &format!("Zero-OCR text pipe [{input_desc} | {engine_desc}].\nPress Super+Alt+L to stop."),
        &format!("waytrans v{}", env!("CARGO_PKG_VERSION")),
    );

    let resolved_profile = args
        .profile
        .clone()
        .or_else(|| find_profile_for_windows(&get_open_window_identities(), None));
    let translator = Arc::new(
        TranslatorService::new(
            engine,
            resolved_api_url.clone(),
            resolved_model.clone(),
            None,
        )
        .with_profile(resolved_profile),
    );
    translator.load_persistent_cache();

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            r.store(false, Ordering::SeqCst);
        });
    }

    let tray_state = tray::TrayState {
        enabled: Arc::new(AtomicBool::new(true)),
        running: Arc::clone(&running),
            };
    let tray_guard = if !args.no_tray {
        tray::start_tray(tray_state.clone())
    } else {
        None
    };

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let reader_running = Arc::clone(&running);
    let stdin_eof = Arc::new(AtomicBool::new(false));
    match args.input {
        CliInputMode::Clipboard => {
            if !tool_available("wl-paste") {
                notify_fallback(
                    "Live Mode Error",
                    "Missing required clipboard tool: wl-paste. Install it via your package manager.",
                    "waytrans",
                );
                let _ = fs::remove_file(pid_path);
                return 1;
            }
            thread::spawn(move || {
                let mut last = String::new();
                while reader_running.load(Ordering::SeqCst) {
                    if let Ok(output) = std::process::Command::new("wl-paste")
                        .args(["--no-newline", "--type", "text"])
                        .output()
                    {
                        if output.status.success() {
                            if let Ok(text) = String::from_utf8(output.stdout) {
                                let trimmed = text.trim();
                                if !trimmed.is_empty() && trimmed != last {
                                    last = trimmed.to_string();
                                    let _ = tx.send(last.clone());
                                }
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(60));
                }
            });
        }
        CliInputMode::Stdin => {
            let eof_flag = Arc::clone(&stdin_eof);
            thread::spawn(move || {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    if !reader_running.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(text) = line {
                        if !text.trim().is_empty() {
                            let _ = tx.send(text);
                        }
                    }
                }
                eof_flag.store(true, Ordering::SeqCst);
            });
        }
        CliInputMode::Vision => {}
    }

    let mut session = TextPipeSession::new(
        overlay,
        Arc::clone(&translator),
        args.source.clone(),
        args.target.clone(),
                mon_w,
        mon_h,
        calibrated_box,
    );

    while running.load(Ordering::SeqCst) {
        let is_enabled = tray_state.enabled.load(Ordering::Relaxed);
        if session.set_paused(!is_enabled) {
            if let Some(ref tg) = tray_guard {
                tg.refresh();
            }
        }
        if !is_enabled {
            while rx.try_recv().is_ok() {}
            thread::sleep(Duration::from_millis(80));
            continue;
        }

        while let Ok(payload) = rx.try_recv() {
            session.ingest_raw(&payload);
        }
        if matches!(args.input, CliInputMode::Stdin)
            && stdin_eof.swap(false, Ordering::SeqCst)
        {
            info!("Text-pipe stdin reached EOF; keeping final subtitle until stopped");
        }
        session.poll_render();
        thread::sleep(Duration::from_millis(20));
    }

    session.shutdown();
    translator.save_persistent_cache();
    if engine == Engine::OpenAi {
        unload_local_ollama_model(resolved_api_url.as_deref(), resolved_model.as_deref());
    }
    let _ = fs::remove_file(pid_path);
    info!("Text-pipe live translation stopped cleanly");
    0
}

#[cfg(target_os = "linux")]
fn run_live_loop(args: &Args) -> i32 {
    let Some(_lock) = acquire_live_lock() else {
        stop_live();
        println!("Live translation stopped.");
        return 0;
    };
    if read_pid_from(&pid_file_path()).is_some() {
        drop(_lock);
        stop_live();
        println!("Live translation stopped.");
        return 0;
    }

    let pid_path = pid_file_path();
    let _ = fs::write(&pid_path, std::process::id().to_string());

    if !matches!(args.input, CliInputMode::Vision) {
        return run_text_pipe_loop(args, &pid_path);
    }

    let use_fullscreen = !args.region;
    if !use_fullscreen {
        if let Err(e) = check_slurp_dependency() {
            notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    }

    let ocr = DynamicOcr::new(
        args.ocr_engine.into(),
        true,
        true,
        args.onnx_model_dir.clone(),
    );
    if let Err(e) = ocr.check_available() {
        eprintln!("OCR engine '{}' unavailable: {e}", ocr.backend_name());
        notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
        let _ = fs::remove_file(&pid_path);
        return 1;
    }

    let appearance = match resolve_overlay_appearance(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Appearance config error: {e}");
            notify_fallback("Config Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };

    let (mut mon_x, mut mon_y, mut mon_w, mut mon_h) = get_active_monitor_geometry();
    let (scan_x, scan_y, scan_w, scan_h) = if use_fullscreen {
        match args.zone {
            CliZone::Bottom => {
                let sh = ((mon_h as f64 * 0.35) as u32).max(1);
                (mon_x, mon_y + (mon_h - sh) as i32, mon_w, sh)
            }
            CliZone::All => (mon_x, mon_y, mon_w, mon_h),
        }
    } else {
        notify_fallback("Live Mode", "Select region to watch...", "waytrans");
        match select_region_slurp("#a6e3a1", "#1e1e2e66") {
            Ok(Some((rx, ry, rw, rh))) => {
                if rw < 25 || rh < 15 {
                    notify_fallback("Live Mode", "Selected region was too small.", "waytrans");
                    let _ = fs::remove_file(&pid_path);
                    return 0;
                }
                if let Some(mon) =
                    get_monitor_for_point(rx + (rw / 2) as i32, ry + (rh / 2) as i32)
                {
                    mon_x = mon.x;
                    mon_y = mon.y;
                    mon_w = mon.width;
                    mon_h = mon.height;
                }
                (rx, ry, rw, rh)
            }
            Ok(None) => {
                println!("Selection cancelled.");
                let _ = fs::remove_file(&pid_path);
                return 0;
            }
            Err(e) => {
                notify_fallback("Capture Error", &e.to_string(), "waytrans");
                let _ = fs::remove_file(&pid_path);
                return 1;
            }
        }
    };

        let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let engine_desc = match (&engine, &resolved_model) {
        (Engine::OpenAi, Some(m)) => format!("ollama:{m}"),
        _ => engine.as_str().to_string(),
    };
    let capture = match WaylandCapture::open(
        args.capture_backend.into(),
        scan_x,
        scan_y,
        scan_w,
        scan_h,
        mon_x,
        mon_y,
        mon_w,
        mon_h,
    ) {
        Ok(c) => c,
        Err(e) => {
            notify_fallback("Capture Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };
    let capture_backend_name = capture.backend_name();
    let (_, _, active_scan_w, active_scan_h) = capture.scan_geometry();
    let (_, _, overlay_mon_w, overlay_mon_h) = capture.monitor_geometry();
    let target_output = capture.monitor_name();
    info!(
        "Live capture backend: {} (captures_own_overlay={})",
        capture_backend_name,
        capture.captures_own_overlay()
    );

    let overlay = match WaylandLayerOverlay::new_for_output(
        overlay_mon_w,
        overlay_mon_h,
        target_output.as_deref(),
        appearance,
    ) {
        Ok(o) => o,
        Err(e) => {
            notify_fallback("Overlay Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };

    notify_fallback(
        "Game HUD Mode Active",
        &format!(
            "🎮 Monitoring ({active_scan_w}x{active_scan_h}) [{engine_desc} | {capture_backend_name}].\nPress Super+Alt+L to stop."
        ),
        &format!("waytrans v{}", env!("CARGO_PKG_VERSION")),
    );

    let resolved_profile = args
        .profile
        .clone()
        .or_else(|| find_profile_for_windows(&get_open_window_identities(), None));
    if args.profile.is_none() {
        if let Some(ref p) = resolved_profile {
            info!("Matched window profile: {p}");
        }
    }

    let translator = Arc::new(
        TranslatorService::new(
            engine,
            resolved_api_url.clone(),
            resolved_model.clone(),
            None,
        )
        .with_profile(resolved_profile),
    );
    translator.load_persistent_cache();

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            r.store(false, Ordering::SeqCst);
        });
    }

    let tray_state = tray::TrayState {
        enabled: Arc::new(AtomicBool::new(true)),
        running: Arc::clone(&running),
            };
    let tray_guard = if !args.no_tray {
        tray::start_tray(tray_state.clone())
    } else {
        None
    };

    let base_interval = Duration::from_secs_f64(args.interval.max(0.05));
    let effective_psm = if !use_fullscreen || matches!(args.zone, CliZone::Bottom) {
        6
    } else {
        11
    };

    let config = LiveSessionConfig::new(
        args.source.clone(),
        args.target.clone(),
        effective_psm,
                base_interval,
    )
    .with_smart_vn_pipeline(args.settle_frames);
    let mut session = LiveSession::new(
        capture,
        ocr,
        overlay,
        Arc::clone(&translator),
        config,
        Instant::now(),
    );

    while running.load(Ordering::SeqCst) {
        let is_enabled = tray_state.enabled.load(Ordering::Relaxed);
        if session.set_paused(!is_enabled) {
            if let Some(ref tg) = tray_guard {
                tg.refresh();
            }
        }
        if !is_enabled {
            thread::sleep(Duration::from_millis(100));
            continue;
        }

        let next_delay = session.tick(Instant::now());
        thread::sleep(next_delay);
    }

    session.shutdown();
    translator.save_persistent_cache();
    if engine == Engine::OpenAi {
        unload_local_ollama_model(resolved_api_url.as_deref(), resolved_model.as_deref());
    }
    let _ = fs::remove_file(&pid_path);
    info!("Live translation stopped cleanly");
    0
}

#[cfg(target_os = "linux")]
fn run_oneshot(args: &Args) -> i32 {
    let region = match select_region_slurp("#89b4fa", "#1e1e2e88") {
        Ok(Some(r)) => r,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("Capture error: {e}");
            notify_fallback("Capture Error", &e.to_string(), "waytrans");
            return 1;
        }
    };
    let (rx, ry, rw, rh) = region;
    let (mon_x, mon_y, mon_w, mon_h, mon_name) =
        if let Some(mon) = get_monitor_for_point(rx + (rw / 2) as i32, ry + (rh / 2) as i32) {
            (mon.x, mon.y, mon.width, mon.height, mon.name)
        } else {
            let (x, y, w, h) = get_active_monitor_geometry();
            (x, y, w, h, None)
        };
    let mut capture = GrimCapture::new(rx, ry, rw, rh, mon_x, mon_y, mon_w, mon_h);
    let frame = match capture.capture() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Capture error: {e}");
            return 1;
        }
    };

    let ocr = DynamicOcr::new(
        args.ocr_engine.into(),
        false,
        false,
        args.onnx_model_dir.clone(),
    );
    let blocks = match read_blocks_from_frame(&ocr, &frame, &args.source, args.psm, &[], 45.0, 62.0)
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("OCR error: {e}");
            notify_fallback("OCR Error", &e.to_string(), "waytrans");
            return 1;
        }
    };
    if blocks.is_empty() {
        notify_fallback("", "No text detected in selected region.", "waytrans");
        return 0;
    }

    let source_text: String = blocks
        .iter()
        .map(|b| b.combined_text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let resolved_profile = args
        .profile
        .clone()
        .or_else(|| find_profile_for_windows(&get_open_window_identities(), None));
    let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let translator = TranslatorService::new(
        engine,
        resolved_api_url.clone(),
        resolved_model.clone(),
        None,
    )
    .with_profile(resolved_profile);
    let translations =
        translator.translate_contextual_blocks(&blocks, rh as i32, &[], &args.source, &args.target);
    let translated_lines: Vec<&str> = translations
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let translated = if !translated_lines.is_empty() {
        translated_lines.join("\n")
    } else {
        match translator.translate_single(&source_text, &args.source, &args.target) {
            Ok(t) if !t.trim().is_empty() => t,
            Ok(_) => {
                notify_fallback(
                    &source_text,
                    "Translation returned empty result.",
                    "waytrans",
                );
                return 0;
            }
            Err(e) => {
                eprintln!("Translation error: {e}");
                notify_fallback("Translation Error", &e.to_string(), "waytrans");
                return 1;
            }
        }
    };

    if !args.no_clipboard {
        copy_to_clipboard(&translated);
    }
    if args.notify || args.no_overlay {
        notify_fallback(
            &source_text,
            &translated,
            &format!("waytrans [{}➔{}]", args.source, args.target),
        );
    }
    if !args.no_overlay {
        let appearance = resolve_overlay_appearance(args).unwrap_or_default();
        if let Ok(mut overlay) =
            WaylandLayerOverlay::new_for_output(mon_w, mon_h, mon_name.as_deref(), appearance)
        {
            let scan_offset = (rx - mon_x, ry - mon_y);
            let mut items = build_oneshot_overlay_items(
                &frame,
                &blocks,
                &translations,
                &translated,
                mon_w as i32,
                mon_h as i32,
                scan_offset,
            );
            let _ = overlay.update_subtitles(&mut items, &[], scan_offset);
            let wait_secs = if args.timeout == 0 { 10 } else { args.timeout };
            thread::sleep(Duration::from_secs(wait_secs));
            overlay.shutdown();
        }
    }
    if engine == Engine::OpenAi {
        unload_local_ollama_model(resolved_api_url.as_deref(), resolved_model.as_deref());
    }
    0
}

#[cfg(target_os = "windows")]
fn stop_live() -> bool {
    signal_stop_live()
}

#[cfg(target_os = "windows")]
fn run_live_loop(args: &Args) -> i32 {
    let Some(instance) = WindowsLiveInstance::acquire() else {
        signal_stop_live();
        println!("Live translation stopped.");
        return 0;
    };

    let ocr = DynamicOcr::new(
        args.ocr_engine.into(),
        true,
        true,
        args.onnx_model_dir.clone(),
    );
    if let Err(e) = ocr.check_available() {
        notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
        return 1;
    }

    let (mon_x, mon_y, mon_w, mon_h) = get_active_monitor_geometry();
    let (scan_x, scan_y, scan_w, scan_h) = match args.zone {
        CliZone::Bottom => {
            let sh = ((mon_h as f64 * 0.35) as u32).max(1);
            (mon_x, mon_y + (mon_h - sh) as i32, mon_w, sh)
        }
        CliZone::All => (mon_x, mon_y, mon_w, mon_h),
    };

        let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());

    let capture =
        match WindowsCapture::new(scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h) {
            Ok(c) => c,
            Err(e) => {
                notify_fallback("Capture Error", &e.to_string(), "waytrans");
                return 1;
            }
        };

    let appearance = match resolve_overlay_appearance(args) {
        Ok(a) => a,
        Err(e) => {
            notify_fallback("Config Error", &e.to_string(), "waytrans");
            return 1;
        }
    };
    let overlay = match WindowsOverlay::new(mon_x, mon_y, mon_w, mon_h, appearance) {
        Ok(o) => o,
        Err(e) => {
            notify_fallback("Overlay Error", &e.to_string(), "waytrans");
            return 1;
        }
    };

    let resolved_profile = args.profile.clone().or_else(|| {
        get_active_window_identity()
            .and_then(|(title, class)| find_profile_for_window(&title, &class, None))
    });
    let translator = Arc::new(
        TranslatorService::new(
            engine,
            resolved_api_url.clone(),
            resolved_model.clone(),
            None,
        )
        .with_profile(resolved_profile),
    );
    translator.load_persistent_cache();

    let running = Arc::new(AtomicBool::new(true));
    {
        let r = Arc::clone(&running);
        let _ = ctrlc::set_handler(move || {
            r.store(false, Ordering::SeqCst);
        });
    }

    let tray_state = tray::TrayState {
        enabled: Arc::new(AtomicBool::new(true)),
        running: Arc::clone(&running),
            };
    let _tray_guard = if !args.no_tray {
        tray::start_tray(tray_state.clone())
    } else {
        None
    };

    let base_interval = Duration::from_secs_f64(args.interval.max(0.05));
    let effective_psm = if matches!(args.zone, CliZone::Bottom) {
        6
    } else {
        11
    };
    let config = LiveSessionConfig::new(
        args.source.clone(),
        args.target.clone(),
        effective_psm,
                base_interval,
    );
    let mut session = LiveSession::new(
        capture,
        ocr,
        overlay,
        Arc::clone(&translator),
        config,
        Instant::now(),
    );

    while running.load(Ordering::SeqCst) && !instance.stop_requested() {
        let is_enabled = tray_state.enabled.load(Ordering::Relaxed);
        session.set_paused(!is_enabled);
        if !is_enabled {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        let current_style = *tray_state.style.lock().unwrap();
        session.set_style(current_style);
        let next_delay = session.tick(Instant::now());
        thread::sleep(next_delay);
    }

    session.shutdown();
    translator.save_persistent_cache();
    if engine == Engine::OpenAi {
        unload_local_ollama_model(resolved_api_url.as_deref(), resolved_model.as_deref());
    }
    info!("Windows live translation stopped cleanly");
    0
}

#[cfg(target_os = "windows")]
fn run_oneshot(args: &Args) -> i32 {
    let (mon_x, mon_y, mon_w, mon_h) = get_active_monitor_geometry();
    let mut capture =
        match WindowsCapture::new(mon_x, mon_y, mon_w, mon_h, mon_x, mon_y, mon_w, mon_h) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Capture error: {e}");
                return 1;
            }
        };
    let frame = match capture.capture() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Capture error: {e}");
            return 1;
        }
    };
    let ocr = DynamicOcr::new(
        args.ocr_engine.into(),
        false,
        false,
        args.onnx_model_dir.clone(),
    );
    let blocks = match read_blocks_from_frame(&ocr, &frame, &args.source, args.psm, &[], 45.0, 62.0)
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("OCR error: {e}");
            return 1;
        }
    };
    if blocks.is_empty() {
        return 0;
    }
    let source_text: String = blocks
        .iter()
        .map(|b| b.combined_text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let resolved_profile = args.profile.clone().or_else(|| {
        get_active_window_identity()
            .and_then(|(title, class)| find_profile_for_window(&title, &class, None))
    });
    let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let translator = TranslatorService::new(engine, resolved_api_url, resolved_model, None)
        .with_profile(resolved_profile);
    let translations = translator.translate_contextual_blocks(
        &blocks,
        frame.height as i32,
        &[],
        &args.source,
        &args.target,
    );
    let translated_lines: Vec<&str> = translations
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let translated = if !translated_lines.is_empty() {
        translated_lines.join("\n")
    } else {
        match translator.translate_single(&source_text, &args.source, &args.target) {
            Ok(t) if !t.trim().is_empty() => t,
            Ok(_) => return 0,
            Err(e) => {
                eprintln!("Translation error: {e}");
                return 1;
            }
        }
    };
    if !args.no_clipboard {
        copy_to_clipboard(&translated);
    }
    if !args.no_overlay {
        let appearance = resolve_overlay_appearance(args).unwrap_or_default();
        if let Ok(mut overlay) = WindowsOverlay::new(mon_x, mon_y, mon_w, mon_h, appearance) {
            let mut items = build_oneshot_overlay_items(
                &frame,
                &blocks,
                &translations,
                &translated,
                mon_w as i32,
                mon_h as i32,
                (0, 0),
            );
            let _ = overlay.update_subtitles(&mut items, &[], (0, 0));
            let wait_secs = if args.timeout == 0 { 10 } else { args.timeout };
            thread::sleep(Duration::from_secs(wait_secs));
            overlay.shutdown();
        }
    }
    0
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run_live_loop(_args: &Args) -> i32 {
    eprintln!("Live capture/overlay backend is not yet implemented on this platform.");
    1
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run_oneshot(_args: &Args) -> i32 {
    eprintln!("Oneshot capture/overlay backend is not yet implemented on this platform.");
    1
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn stop_live() -> bool {
    false
}

fn build_oneshot_overlay_items(
    frame: &Frame,
    blocks: &[DialogueBlock],
    translations: &[String],
    fallback_translation: &str,
    mon_w: i32,
    mon_h: i32,
    scan_offset: (i32, i32),
) -> Vec<OverlayItem> {
    let mut items = Vec::new();
    for (block, trans) in blocks.iter().zip(translations.iter()) {
        let trimmed = trans.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (pos_x, pos_y, font_size, max_width, est_height) = compute_smart_placement(
            block,
            trimmed,
            mon_w,
            mon_h,
            scan_offset,
                    );
        let sampled_style = sample_text_block_style(frame, block.rect());
        let text_style = sampled_style.map(|mut st| {
            if let Some(ref mut surf) = st.surface_rect {
                surf.left += scan_offset.0;
                surf.right += scan_offset.0;
                surf.top += scan_offset.1;
                surf.bottom += scan_offset.1;
            }
            st
        });
        items.push(OverlayItem {
            pos_x,
            pos_y,
            font_size,
            max_width,
            est_height,
            actual_w: 0,
            trans: trimmed.to_string(),
            src_left_mon: scan_offset.0 + block.left,
            src_w: block.width(),
            src_top_mon: scan_offset.1 + block.top,
            src_bottom_mon: scan_offset.1 + block.bottom,
            bg_patch: sample_background_patch(frame, block.rect())
                .map(|p| std::sync::Arc::new(p.translated(scan_offset.0, scan_offset.1))),
            bg_rgba: sampled_style.map(|s| s.bg_rgba),
            bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
            text_style,
            mask_mode: MaskMode::InkPatch,
        });
    }
    if items.is_empty() && !fallback_translation.trim().is_empty() {
        let full_rect =
            waytrans_core::Rect::from_xywh(0, 0, frame.width as i32, frame.height as i32);
        let sampled_style = sample_text_block_style(frame, full_rect);
        let text_style = sampled_style.map(|mut st| {
            if let Some(ref mut surf) = st.surface_rect {
                surf.left += scan_offset.0;
                surf.right += scan_offset.0;
                surf.top += scan_offset.1;
                surf.bottom += scan_offset.1;
            }
            st
        });
        items.push(OverlayItem {
            pos_x: scan_offset.0.max(8),
            pos_y: scan_offset.1.max(8),
            font_size: 16,
            max_width: (frame.width as i32).min(850),
            est_height: (frame.height as i32).max(40),
            actual_w: (frame.width as i32).min(850),
            trans: fallback_translation.trim().to_string(),
            src_left_mon: scan_offset.0,
            src_w: frame.width as i32,
            src_top_mon: scan_offset.1,
            src_bottom_mon: scan_offset.1 + frame.height as i32,
            bg_patch: None,
            bg_rgba: sampled_style.map(|s| s.bg_rgba),
            bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
            text_style,
            mask_mode: MaskMode::InkPatch,
        });
    }
    items
}

fn resolve_overlay_appearance(args: &Args) -> waytrans_core::Result<OverlayAppearance> {
    let file_overrides = load_appearance_config(args.config.as_deref())?;
    let cli_overrides = AppearanceOverrides {
        font_family: args.font_family.clone(),
        font_scale: args.font_scale,
        outline_color: args.outline_color.clone(),
        contrast: args.contrast.map(Into::into),
    };
    OverlayAppearance::resolve(file_overrides.as_ref(), &cli_overrides)
}

fn main() {
    let args = Args::parse();
    if args.interval < 0.05 {
        eprintln!("error: --interval must be at least 0.05 seconds.");
        std::process::exit(2);
    }
    if !(0..=13).contains(&args.psm) {
        eprintln!("error: --psm must be between 0 and 13.");
        std::process::exit(2);
    }

    let filter = if args.verbose { "debug" } else { "warn" };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .try_init();

    if args.stop_live {
        if stop_live() {
            println!("Live translation stopped.");
        } else {
            println!("No active live translation session found.");
        }
        return;
    }

    if args.setup_models {
        let result = match args.ocr_engine {
            CliOcrEngine::Tesseract => setup_japanese_models(),
            CliOcrEngine::Onnx => setup_onnx_models(args.onnx_model_dir.as_deref()).map(|_| ()),
            CliOcrEngine::Auto | CliOcrEngine::Meiki => {
                waytrans_ocr::setup_meiki_models(args.onnx_model_dir.as_deref()).map(|_| ())
            }
        };
        if let Err(e) = result {
            eprintln!("Error setting up models: {e}");
            std::process::exit(1);
        }
        return;
    }

    let code = if args.live {
        run_live_loop(&args)
    } else {
        run_oneshot(&args)
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_capture_backend_flag_with_auto_default() {
        let default_args = Args::try_parse_from(["waytrans", "--live"]).unwrap();
        assert_eq!(default_args.capture_backend, CliCaptureBackend::Auto);
        assert_eq!(default_args.ocr_engine, CliOcrEngine::Auto);

        let portal_args =
            Args::try_parse_from(["waytrans", "--live", "--capture-backend", "portal"]).unwrap();
        assert_eq!(portal_args.capture_backend, CliCaptureBackend::Portal);

        let grim_args =
            Args::try_parse_from(["waytrans", "--live", "--capture-backend", "grim"]).unwrap();
        assert_eq!(grim_args.capture_backend, CliCaptureBackend::Grim);
    }

    #[test]
    fn parses_setup_models_with_onnx_engine_and_model_dir() {
        let args = Args::try_parse_from([
            "waytrans",
            "--setup-models",
            "--ocr-engine",
            "onnx",
            "--onnx-model-dir",
            "/tmp/onnx-models",
        ])
        .unwrap();
        assert!(args.setup_models);
        assert_eq!(args.ocr_engine, CliOcrEngine::Onnx);
        assert_eq!(args.onnx_model_dir, Some(PathBuf::from("/tmp/onnx-models")));
    }
}
