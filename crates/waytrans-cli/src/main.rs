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
use waytrans_core::runtime::{LiveSession, LiveSessionConfig};
use waytrans_core::text_pipe::TextPipeSession;
use waytrans_core::translator::{
    detect_local_ollama_model, find_profile_for_windows, unload_local_ollama_model,
    TranslatorService,
};
use waytrans_core::{
    load_appearance_config, AppearanceOverrides, CaptureTrust, ContrastMode, DialogueBlock,
    Engine, Frame, MaskMode, OcclusionMode, OverlayAppearance, OverlayItem, OverlayPresenter,
    Rect, RegionSpec, RenderPlan, ScreenCapture,
};
use waytrans_ocr::{
    read_blocks_from_frame, setup_japanese_models, setup_onnx_models, DynamicOcr, OcrBackendKind,
};

use waytrans_wayland::{
    check_slurp_dependency, copy_to_clipboard,
    find_single_window_containing_rect, get_active_monitor_geometry, get_monitor_for_point,
    get_open_window_identities, hypr_ipc_paths, hypr_ipc_status, list_ext_toplevels,
    notify_fallback, probe_wayland_protocols, query_hypr_monitors_info, query_hypr_windows_info,
    select_region_slurp, which_exists, CaptureBackendPreference, CaptureOpenOptions,
    GrimCapture, HyprMonitorInfo, HyprWindowInfo, WaylandCapture, WaylandLayerOverlay,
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
    #[value(name = "ext-copy")]
    ExtCopy,
    Portal,
    Composited,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliInputMode {
    Vision,
    Clipboard,
    Stdin,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CliOverlayOcclusion {
    Clip,
    Hide,
    Off,
}

impl From<CliOverlayOcclusion> for OcclusionMode {
    fn from(m: CliOverlayOcclusion) -> Self {
        match m {
            CliOverlayOcclusion::Clip => OcclusionMode::Clip,
            CliOverlayOcclusion::Hide => OcclusionMode::Hide,
            CliOverlayOcclusion::Off => OcclusionMode::Off,
        }
    }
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

impl From<CliCaptureBackend> for CaptureBackendPreference {
    fn from(b: CliCaptureBackend) -> Self {
        match b {
            CliCaptureBackend::Auto => CaptureBackendPreference::Auto,
            CliCaptureBackend::ExtCopy => CaptureBackendPreference::ExtCopy,
            CliCaptureBackend::Portal => CaptureBackendPreference::Portal,
            CliCaptureBackend::Composited => CaptureBackendPreference::Composited,
        }
    }
}

fn validate_composited_live_contract(
    backend: CliCaptureBackend,
    allow_composited: bool,
    no_overlay: bool,
    manual_scan: bool,
    non_overlapping: bool,
    region: bool,
    zone: CliZone,
) -> std::result::Result<(), String> {
    if backend != CliCaptureBackend::Composited {
        return Ok(());
    }
    if !allow_composited {
        return Err(
            "--capture-backend composited requires --allow-composited (composited capture includes the waytrans overlay)"
                .to_string(),
        );
    }
    if no_overlay || manual_scan {
        return Ok(());
    }
    if non_overlapping {
        if region || matches!(zone, CliZone::Bottom) {
            return Ok(());
        }
        return Err(
            "--non-overlapping composited live capture requires a bounded scan region (--region or --zone bottom)"
                .to_string(),
        );
    }
    Err(
        "composited live capture overlaps the overlay and cannot run continuously; pass --no-overlay, --manual-scan, or --non-overlapping with --zone bottom/--region"
            .to_string(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayPolicy {
    FullOverlay,
    NoOverlay,
    NonOverlapping { scan_rect: Rect },
}

fn resolve_overlay_policy(
    trust: CaptureTrust,
    no_overlay: bool,
    manual_scan: bool,
    non_overlapping: bool,
    scan_rect: Rect,
) -> std::result::Result<OverlayPolicy, String> {
    if no_overlay {
        return Ok(OverlayPolicy::NoOverlay);
    }
    if trust == CaptureTrust::Isolated {
        return Ok(OverlayPolicy::FullOverlay);
    }
    if manual_scan {
        return Ok(OverlayPolicy::FullOverlay);
    }
    if non_overlapping {
        return Ok(OverlayPolicy::NonOverlapping { scan_rect });
    }
    Err(
        "composited live capture overlaps the overlay and cannot run continuously; pass --no-overlay, --manual-scan, or --non-overlapping"
            .to_string(),
    )
}

struct NoopOverlay;

impl OverlayPresenter for NoopOverlay {
    fn present(&mut self, _plan: RenderPlan) -> waytrans_core::Result<Vec<Rect>> {
        Ok(Vec::new())
    }
}

struct NonOverlappingOverlay<O: OverlayPresenter> {
    inner: O,
    scan_rect: Rect,
}

impl<O: OverlayPresenter> NonOverlappingOverlay<O> {
    fn new(inner: O, scan_rect: Rect) -> Self {
        Self { inner, scan_rect }
    }
}

fn rects_intersect(a: Rect, b: Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

fn overlay_item_cover_rect(item: &OverlayItem) -> Rect {
    Rect {
        left: item.pos_x,
        top: item.pos_y,
        right: item.pos_x + item.actual_w.max(1),
        bottom: item.pos_y + item.est_height.max(1),
    }
}

fn overlay_item_source_rect(item: &OverlayItem) -> Rect {
    Rect {
        left: item.src_left_mon,
        top: item.src_top_mon,
        right: item.src_left_mon + item.src_w,
        bottom: item.src_bottom_mon,
    }
}

fn overlay_item_patch_rect(item: &OverlayItem) -> Option<Rect> {
    item.bg_patch.as_ref().map(|patch| {
        Rect::from_xywh(
            patch.left,
            patch.top,
            patch.width as i32,
            patch.height as i32,
        )
    })
}

fn overlay_item_paints_in_rect(item: &OverlayItem, scan_rect: Rect) -> bool {
    if rects_intersect(overlay_item_cover_rect(item), scan_rect) {
        return true;
    }
    if let Some(patch_rect) = overlay_item_patch_rect(item) {
        if rects_intersect(patch_rect, scan_rect) {
            return true;
        }
    }
    item.mask_mode != MaskMode::Ignore
        && rects_intersect(overlay_item_source_rect(item), scan_rect)
}

impl<O: OverlayPresenter> OverlayPresenter for NonOverlappingOverlay<O> {
    fn present(&mut self, mut plan: RenderPlan) -> waytrans_core::Result<Vec<Rect>> {
        plan.items
            .retain(|item| !overlay_item_paints_in_rect(item, self.scan_rect));
        plan.visible = plan.visible && !plan.items.is_empty();
        self.inner.present(plan)
    }

    fn shutdown(&mut self) {
        self.inner.shutdown();
    }
}

enum LiveOverlay {
    Noop(NoopOverlay),
    Full(WaylandLayerOverlay),
    NonOverlapping(NonOverlappingOverlay<WaylandLayerOverlay>),
}

impl OverlayPresenter for LiveOverlay {
    fn present(&mut self, plan: RenderPlan) -> waytrans_core::Result<Vec<Rect>> {
        match self {
            LiveOverlay::Noop(overlay) => overlay.present(plan),
            LiveOverlay::Full(overlay) => overlay.present(plan),
            LiveOverlay::NonOverlapping(overlay) => overlay.present(plan),
        }
    }

    fn shutdown(&mut self) {
        match self {
            LiveOverlay::Noop(overlay) => overlay.shutdown(),
            LiveOverlay::Full(overlay) => overlay.shutdown(),
            LiveOverlay::NonOverlapping(overlay) => overlay.shutdown(),
        }
    }
}

static MANUAL_SCAN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigusr1(_: libc::c_int) {
    MANUAL_SCAN_REQUESTED.store(true, Ordering::SeqCst);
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
        env = "WAYTRANS_WINDOW",
        help = "Target Wayland window identifier, app_id, or title substring for ext-copy capture"
    )]
    window: Option<String>,

    #[arg(
        long,
        help = "List capturable Wayland toplevel windows and exit"
    )]
    list_windows: bool,

    #[arg(
        long,
        help = "Report Wayland capture protocol support and Hyprland IPC status"
    )]
    doctor: bool,

    #[arg(
        long,
        env = "WAYTRANS_CAPTURE_BACKEND",
        value_enum,
        default_value_t = CliCaptureBackend::Auto,
        help = "Wayland live capture backend ('auto', 'ext-copy', 'portal', or 'composited')"
    )]
    capture_backend: CliCaptureBackend,

    #[arg(long, env = "WAYTRANS_ALLOW_COMPOSITED")]
    allow_composited: bool,

    #[arg(long)]
    non_overlapping: bool,

    #[arg(long)]
    manual_scan: bool,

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

    #[arg(
        long,
        env = "WAYTRANS_OVERLAY_OCCLUSION",
        value_enum,
        default_value_t = CliOverlayOcclusion::Clip,
        help = "Behavior when higher-z windows overlap the game ('clip', 'hide', or 'off')"
    )]
    overlay_occlusion: CliOverlayOcclusion,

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

struct LiveLock {
    file: File,
}

impl Drop for LiveLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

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
    info!("Live capture backend: text-pipe ({input_desc}, trust=Isolated)");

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

    let overlay = if args.no_overlay {
        LiveOverlay::Noop(NoopOverlay)
    } else {
        match WaylandLayerOverlay::new(mon_w, mon_h, appearance) {
            Ok(o) => LiveOverlay::Full(o),
            Err(e) => {
                notify_fallback("Overlay Error", &e.to_string(), "waytrans");
                let _ = fs::remove_file(pid_path);
                return 1;
            }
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
            if !which_exists("wl-paste") {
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

fn window_matches_selector(window: &HyprWindowInfo, selector: &str) -> bool {
    let selector = selector.trim();
    if selector.is_empty() {
        return false;
    }
    if window.stable_id.as_deref() == Some(selector) {
        return true;
    }
    let lower = selector.to_ascii_lowercase();
    window.class.eq_ignore_ascii_case(selector)
        || window.initial_class.eq_ignore_ascii_case(selector)
        || window.title.to_ascii_lowercase().contains(&lower)
        || window.initial_title.to_ascii_lowercase().contains(&lower)
        || window.class.to_ascii_lowercase().contains(&lower)
        || window.initial_class.to_ascii_lowercase().contains(&lower)
}

fn profile_matched_window_identifiers_for(
    clients: &[HyprWindowInfo],
    monitors: &[HyprMonitorInfo],
) -> Vec<String> {
    let mut matched = Vec::new();
    for client in clients {
        if !client.mapped || client.hidden {
            continue;
        }
        let Some(stable_id) = client.stable_id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let on_active_workspace = monitors
            .iter()
            .find(|m| m.id == client.monitor_id)
            .and_then(|m| m.active_workspace_id)
            .zip(client.workspace_id)
            .map(|(active, workspace)| active == workspace)
            .unwrap_or(false);
        if !on_active_workspace {
            continue;
        }
        let title = if !client.title.is_empty() {
            client.title.clone()
        } else {
            client.initial_title.clone()
        };
        let class = if !client.class.is_empty() {
            client.class.clone()
        } else {
            client.initial_class.clone()
        };
        if find_profile_for_windows(&[(title, class)], None).is_some()
            && !matched.iter().any(|id| id == stable_id)
        {
            matched.push(stable_id.to_string());
        }
    }
    matched
}

fn profile_matched_window_identifiers() -> Vec<String> {
    let clients = query_hypr_windows_info();
    let monitors = query_hypr_monitors_info();
    profile_matched_window_identifiers_for(&clients, &monitors)
}

fn normalize_region_to_window(
    region: (i32, i32, u32, u32),
    requested_window: Option<&str>,
) -> Result<Option<(RegionSpec, String)>, String> {
    let clients = query_hypr_windows_info();
    let monitors = query_hypr_monitors_info();
    let Some((window, spec)) = find_single_window_containing_rect(&clients, &monitors, region)
    else {
        return Ok(None);
    };
    if let Some(selector) = requested_window.map(str::trim).filter(|s| !s.is_empty()) {
        if !window_matches_selector(window, selector) {
            return Err(format!(
                "Selected region is inside window '{}' which does not match --window '{selector}'",
                window.stable_id.as_deref().unwrap_or(&window.address)
            ));
        }
    }
    Ok(Some((
        spec,
        window.stable_id.clone().unwrap_or_default(),
    )))
}

fn run_list_windows() -> i32 {
    match list_ext_toplevels() {
        Ok(entries) => {
            if entries.is_empty() {
                println!("No live toplevel windows found.");
            }
            for entry in entries {
                let geometry = match entry.geometry {
                    Some((x, y, w, h)) => format!("{x},{y} {w}x{h}"),
                    None => "unknown".to_string(),
                };
                let monitor = entry.monitor_name.as_deref().unwrap_or("unknown");
                println!(
                    "{}  app_id={}  title={}  geometry={}  monitor={}  focused={}  fullscreen={}",
                    entry.identifier,
                    entry.app_id,
                    entry.title,
                    geometry,
                    monitor,
                    entry.focused,
                    entry.fullscreen
                );
            }
            0
        }
        Err(err) => {
            eprintln!("Failed to list windows: {err}");
            1
        }
    }
}

fn format_doctor_ocr_line(ocr: &DynamicOcr) -> String {
    let backend = ocr.backend_name();
    let fallback_warning = ocr.fallback_warning();
    match ocr.check_available() {
        Ok(detail) => format_doctor_ocr_status(backend, Ok(detail.as_str()), fallback_warning),
        Err(err) => {
            let detail = err.to_string();
            format_doctor_ocr_status(backend, Err(detail.as_str()), fallback_warning)
        }
    }
}

fn format_doctor_ocr_status(
    backend: &str,
    availability: std::result::Result<&str, &str>,
    fallback_warning: Option<&str>,
) -> String {
    match availability {
        Ok(detail) => {
            if let Some(warning) = fallback_warning {
                let single_line = warning.replace(['\n', '\r'], " ");
                format!("ocr: WARN ({backend}; {single_line})")
            } else {
                format!("ocr: OK ({backend}: {detail})")
            }
        }
        Err(detail) => {
            let detail = detail.replace(['\n', '\r'], " ");
            if let Some(warning) = fallback_warning {
                let single_line = warning.replace(['\n', '\r'], " ");
                format!("ocr: FAIL ({backend}: {detail}; {single_line})")
            } else {
                format!("ocr: FAIL ({backend}: {detail})")
            }
        }
    }
}

fn format_live_hud_notification(
    active_scan_w: u32,
    active_scan_h: u32,
    engine_desc: &str,
    ocr_backend_name: &str,
    capture_backend_name: &str,
    fallback_warning: Option<&str>,
) -> String {
    let mut message = format!(
        "🎮 Monitoring ({active_scan_w}x{active_scan_h}) [{engine_desc} | ocr:{ocr_backend_name} | {capture_backend_name}].\nPress Super+Alt+L to stop."
    );
    if fallback_warning.is_some() {
        message.push_str("\nNote: neural OCR unavailable; using tesseract fallback.");
    }
    message
}

fn run_doctor(args: &Args) -> i32 {
    let support = probe_wayland_protocols();
    if support.connected {
        let detail = std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "connected".to_string());
        println!("wayland: OK ({detail})");
    } else {
        let detail = support
            .error
            .as_deref()
            .unwrap_or("connection failed")
            .replace(['\n', '\r'], " ");
        println!("wayland: FAIL ({detail})");
    }
    let globals = [
        (
            "ext_foreign_toplevel_list_v1",
            support.foreign_toplevel_list,
            true,
        ),
        (
            "ext_foreign_toplevel_image_capture_source_manager_v1",
            support.foreign_toplevel_image_capture_source_manager,
            true,
        ),
        (
            "ext_image_copy_capture_manager_v1",
            support.image_copy_capture_manager,
            true,
        ),
        ("wl_shm", support.wl_shm, true),
        (
            "zwlr_foreign_toplevel_manager_v1",
            support.wlr_foreign_toplevel_manager,
            false,
        ),
    ];
    for (name, present, required) in globals {
        if present {
            println!("{name}: OK (advertised)");
        } else if required {
            println!("{name}: MISSING (required for ext-copy)");
        } else {
            println!("{name}: UNAVAILABLE (optional)");
        }
    }
    if support.ext_copy_available() {
        println!("ext-copy: OK (all required protocols advertised)");
    } else if !support.connected {
        println!("ext-copy: FAIL (Wayland connection unavailable)");
    } else {
        println!(
            "ext-copy: FAIL (missing {})",
            support.missing_ext_copy_protocols().join(", ")
        );
    }
    let (ipc, events) = hypr_ipc_status();
    let paths = hypr_ipc_paths();
    let ipc_detail = paths
        .as_ref()
        .map(|(path, _)| path.display().to_string())
        .unwrap_or_else(|| "HYPRLAND_INSTANCE_SIGNATURE unavailable".to_string());
    if ipc {
        println!("hyprland-ipc: OK ({ipc_detail})");
    } else {
        println!("hyprland-ipc: UNAVAILABLE ({ipc_detail})");
    }
    let events_detail = paths
        .as_ref()
        .map(|(_, path)| path.display().to_string())
        .unwrap_or_else(|| "HYPRLAND_INSTANCE_SIGNATURE unavailable".to_string());
    if events {
        println!("hyprland-events: OK ({events_detail})");
    } else {
        println!("hyprland-events: UNAVAILABLE ({events_detail})");
    }
    for (key, tool) in [("grim", "grim"), ("slurp", "slurp"), ("hyprctl", "hyprctl")] {
        if which_exists(tool) {
            println!("{key}: OK (found on PATH)");
        } else {
            println!("{key}: MISSING (not found on PATH)");
        }
    }
    let ocr = DynamicOcr::new(
        args.ocr_engine.into(),
        false,
        false,
        args.onnx_model_dir.clone(),
    );
    println!("{}", format_doctor_ocr_line(&ocr));
    0
}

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

    if let Err(message) = validate_composited_live_contract(
        args.capture_backend,
        args.allow_composited,
        args.no_overlay,
        args.manual_scan,
        args.non_overlapping,
        args.region,
        args.zone,
    ) {
        eprintln!("Capture contract error: {message}");
        notify_fallback("Capture Error", &message, "waytrans");
        let _ = fs::remove_file(&pid_path);
        return 1;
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
    let ocr_backend_name = ocr.backend_name();
    let ocr_fallback_warning = ocr.fallback_warning().map(str::to_string);
    info!("Live OCR backend: {ocr_backend_name}");

    let appearance = match resolve_overlay_appearance(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Appearance config error: {e}");
            notify_fallback("Config Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };

    let backend_preference: CaptureBackendPreference = args.capture_backend.into();
    let (mut mon_x, mut mon_y, mut mon_w, mut mon_h) = get_active_monitor_geometry();
    let mut ext_region = match args.zone {
        CliZone::Bottom => Some(RegionSpec::bottom_fraction(0.35)),
        CliZone::All => Some(RegionSpec::full()),
    };
    let mut auto_region_selector: Option<String> = None;
    let mut skip_ext_copy = false;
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
            Ok(Some(selected @ (rx, ry, rw, rh))) => {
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
                ext_region = None;
                if matches!(
                    backend_preference,
                    CaptureBackendPreference::ExtCopy | CaptureBackendPreference::Auto
                ) {
                    match normalize_region_to_window(selected, args.window.as_deref()) {
                        Ok(Some((spec, identifier))) => {
                            ext_region = Some(spec);
                            if args.window.is_none() && !identifier.is_empty() {
                                auto_region_selector = Some(identifier);
                            }
                        }
                        Ok(None) => {
                            if backend_preference == CaptureBackendPreference::ExtCopy {
                                let message =
                                    "Selected region must lie within a single window for ext-copy capture";
                                eprintln!("{message}");
                                notify_fallback("Capture Error", message, "waytrans");
                                let _ = fs::remove_file(&pid_path);
                                return 1;
                            }
                            skip_ext_copy = true;
                        }
                        Err(message) => {
                            eprintln!("{message}");
                            notify_fallback("Capture Error", &message, "waytrans");
                            let _ = fs::remove_file(&pid_path);
                            return 1;
                        }
                    }
                }
                selected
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
    let mut capture_options =
        CaptureOpenOptions::default().with_allow_composited(args.allow_composited);
    if let Some(window) = args.window.clone().or(auto_region_selector) {
        capture_options = capture_options.with_window(window);
    } else if use_fullscreen {
        let preferred = profile_matched_window_identifiers();
        if !preferred.is_empty() {
            capture_options = capture_options.with_preferred_identifiers(preferred);
        }
    }
    if let Some(region) = ext_region {
        capture_options = capture_options.with_region(region);
    }
    let effective_preference = if skip_ext_copy {
        CaptureBackendPreference::Portal
    } else {
        backend_preference
    };
    let capture = match WaylandCapture::open_with_options(
        effective_preference,
        capture_options,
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
    let (scan_origin_x, scan_origin_y, active_scan_w, active_scan_h) = capture.scan_geometry();
    let (monitor_origin_x, monitor_origin_y, overlay_mon_w, overlay_mon_h) =
        capture.monitor_geometry();
    let target_output = capture.monitor_name();
    info!(
        "Live capture backend: {} (trust={:?})",
        capture_backend_name,
        capture.capture_trust()
    );

    let scan_rect = Rect::from_xywh(
        scan_origin_x - monitor_origin_x,
        scan_origin_y - monitor_origin_y,
        active_scan_w as i32,
        active_scan_h as i32,
    );
    let overlay_policy = match resolve_overlay_policy(
        capture.capture_trust(),
        args.no_overlay,
        args.manual_scan,
        args.non_overlapping,
        scan_rect,
    ) {
        Ok(policy) => policy,
        Err(message) => {
            eprintln!("Capture contract error: {message}");
            notify_fallback("Capture Error", &message, "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };
    let overlay = match overlay_policy {
        OverlayPolicy::NoOverlay => LiveOverlay::Noop(NoopOverlay),
        OverlayPolicy::FullOverlay => match WaylandLayerOverlay::new_for_output(
            overlay_mon_w,
            overlay_mon_h,
            target_output.as_deref(),
            appearance,
        ) {
            Ok(o) => LiveOverlay::Full(o),
            Err(e) => {
                notify_fallback("Overlay Error", &e.to_string(), "waytrans");
                let _ = fs::remove_file(&pid_path);
                return 1;
            }
        },
        OverlayPolicy::NonOverlapping { scan_rect } => {
            match WaylandLayerOverlay::new_for_output(
                overlay_mon_w,
                overlay_mon_h,
                target_output.as_deref(),
                appearance,
            ) {
                Ok(o) => LiveOverlay::NonOverlapping(NonOverlappingOverlay::new(o, scan_rect)),
                Err(e) => {
                    notify_fallback("Overlay Error", &e.to_string(), "waytrans");
                    let _ = fs::remove_file(&pid_path);
                    return 1;
                }
            }
        }
    };

    notify_fallback(
        "Game HUD Mode Active",
        &format_live_hud_notification(
            active_scan_w,
            active_scan_h,
            &engine_desc,
            ocr_backend_name,
            capture_backend_name,
            ocr_fallback_warning.as_deref(),
        ),
        &format!("waytrans v{}", env!("CARGO_PKG_VERSION")),
    );

    let resolved_profile = args.profile.clone().or_else(|| {
        let mut windows = Vec::new();
        if let Some(identity) = capture.target_window_identity() {
            windows.push(identity);
        }
        for identity in get_open_window_identities() {
            if !windows.contains(&identity) {
                windows.push(identity);
            }
        }
        find_profile_for_windows(&windows, None)
    });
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

    if args.manual_scan {
        MANUAL_SCAN_REQUESTED.store(false, Ordering::SeqCst);
        unsafe {
            libc::signal(libc::SIGUSR1, handle_sigusr1 as *const () as libc::sighandler_t);
        }
    }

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
    .with_smart_vn_pipeline(args.settle_frames)
    .with_occlusion_mode(args.overlay_occlusion.into());
    let mut session = LiveSession::new(
        capture,
        ocr,
        overlay,
        Arc::clone(&translator),
        config,
        Instant::now(),
    );

    let mut startup_manual_scan = args.manual_scan;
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

        if args.manual_scan {
            let requested = std::mem::take(&mut startup_manual_scan)
                || MANUAL_SCAN_REQUESTED.swap(false, Ordering::SeqCst);
            if !requested {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            session.trigger_manual_scan();
            let deadline = Instant::now() + Duration::from_secs(10);
            while running.load(Ordering::SeqCst) && Instant::now() < deadline {
                let next_delay = session.step_once(Instant::now());
                if session.is_idle() {
                    break;
                }
                thread::sleep(next_delay.min(Duration::from_millis(50)));
            }
            continue;
        }

        let next_delay = session.step_once(Instant::now());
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
            let items = build_oneshot_overlay_items(
                &frame,
                &blocks,
                &translations,
                &translated,
                mon_w as i32,
                mon_h as i32,
                scan_offset,
            );
            let plan = RenderPlan::visible(1, items, Vec::new(), scan_offset, Vec::new());
            let _ = overlay.present(plan);
            if args.timeout == 0 {
                let running = Arc::new(AtomicBool::new(true));
                let r = Arc::clone(&running);
                let _ = ctrlc::set_handler(move || {
                    r.store(false, Ordering::SeqCst);
                });
                while running.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(100));
                }
            } else {
                thread::sleep(Duration::from_secs(args.timeout));
            }
            overlay.shutdown();
        }
    }
    if engine == Engine::OpenAi {
        unload_local_ollama_model(resolved_api_url.as_deref(), resolved_model.as_deref());
    }
    0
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
        items.push(OverlayItem::from_placed_block(
            waytrans_core::PlacedOverlayBlock {
                bg_patch: sample_background_patch(frame, block.rect()).map(Arc::new),
                pos_x,
                pos_y,
                font_size,
                max_width,
                est_height,
                trans: trimmed,
                src_rect: block.rect(),
                bg_rgba: sampled_style.map(|s| s.bg_rgba),
                bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
                text_style: sampled_style,
                mask_mode: MaskMode::InkPatch,
            },
            scan_offset,
        ));
    }
    if items.is_empty() && !fallback_translation.trim().is_empty() {
        let full_rect =
            waytrans_core::Rect::from_xywh(0, 0, frame.width as i32, frame.height as i32);
        let sampled_style = sample_text_block_style(frame, full_rect);
        let max_width = (frame.width as i32).min(850);
        items.push(OverlayItem::from_placed_block(
            waytrans_core::PlacedOverlayBlock {
                bg_patch: None,
                pos_x: scan_offset.0.max(8),
                pos_y: scan_offset.1.max(8),
                font_size: 16,
                max_width,
                est_height: (frame.height as i32).max(40),
                trans: fallback_translation.trim(),
                src_rect: full_rect,
                bg_rgba: sampled_style.map(|s| s.bg_rgba),
                bg_gradient: sampled_style.and_then(|s| s.bg_gradient),
                text_style: sampled_style,
                mask_mode: MaskMode::InkPatch,
            },
            scan_offset,
        ));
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
    if args.list_windows {
        std::process::exit(run_list_windows());
    }
    if args.doctor {
        std::process::exit(run_doctor(&args));
    }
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

        let composited_args = Args::try_parse_from([
            "waytrans",
            "--live",
            "--capture-backend",
            "composited",
            "--allow-composited",
            "--non-overlapping",
            "--manual-scan",
        ])
        .unwrap();
        assert_eq!(
            composited_args.capture_backend,
            CliCaptureBackend::Composited
        );
        assert!(composited_args.allow_composited);
        assert!(composited_args.non_overlapping);
        assert!(composited_args.manual_scan);

        let ext_args = Args::try_parse_from([
            "waytrans",
            "--live",
            "--capture-backend",
            "ext-copy",
            "--window",
            "steam_app_1113000",
        ])
        .unwrap();
        assert_eq!(ext_args.capture_backend, CliCaptureBackend::ExtCopy);
        assert_eq!(ext_args.window.as_deref(), Some("steam_app_1113000"));
        assert!(!ext_args.list_windows);
        assert!(!ext_args.doctor);
    }

    #[test]
    fn parses_diagnostic_flags() {
        let list_args = Args::try_parse_from(["waytrans", "--list-windows"]).unwrap();
        assert!(list_args.list_windows);
        assert!(!list_args.doctor);
        let doctor_args = Args::try_parse_from(["waytrans", "--doctor"]).unwrap();
        assert!(doctor_args.doctor);
        assert!(!doctor_args.list_windows);
    }

    #[test]
    fn composited_contract_requires_allow_composited() {
        let result = validate_composited_live_contract(
            CliCaptureBackend::Composited,
            false,
            false,
            false,
            false,
            true,
            CliZone::Bottom,
        );
        assert!(result.is_err());
    }

    #[test]
    fn composited_contract_rejects_continuous_overlapping_mode() {
        let result = validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            false,
            false,
            false,
            false,
            CliZone::All,
        );
        assert!(result.is_err());
    }

    #[test]
    fn composited_contract_rejects_non_overlapping_fullscreen_zone() {
        let result = validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            false,
            false,
            true,
            false,
            CliZone::All,
        );
        assert!(result.is_err());
    }

    #[test]
    fn composited_contract_accepts_non_overlapping_bounded_roi() {
        assert!(validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            false,
            false,
            true,
            false,
            CliZone::Bottom,
        )
        .is_ok());
        assert!(validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            false,
            false,
            true,
            true,
            CliZone::All,
        )
        .is_ok());
    }

    #[test]
    fn composited_contract_accepts_manual_scan_and_no_overlay() {
        assert!(validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            false,
            true,
            false,
            false,
            CliZone::All,
        )
        .is_ok());
        assert!(validate_composited_live_contract(
            CliCaptureBackend::Composited,
            true,
            true,
            false,
            false,
            false,
            CliZone::All,
        )
        .is_ok());
    }

    #[test]
    fn profile_matched_windows_exclude_hidden_unmapped_and_other_workspaces() {
        let monitor = HyprMonitorInfo {
            id: 0,
            name: Some("DP-1".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
            active_workspace_id: Some(1),
        };
        let window = |stable_id: &str,
                      mapped: bool,
                      hidden: bool,
                      monitor_id: i32,
                      workspace_id: Option<i32>| HyprWindowInfo {
            address: format!("0x{stable_id}"),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            monitor_id,
            workspace_id,
            mapped,
            hidden,
            floating: false,
            pinned: false,
            focus_history_id: 1,
            fullscreen: 0,
            stable_id: Some(stable_id.into()),
            title: "Persona 4 Golden".into(),
            class: "steam_app_1113000".into(),
            initial_title: String::new(),
            initial_class: String::new(),
        };
        let clients = vec![
            window("visible", true, false, 0, Some(1)),
            window("hidden", true, true, 0, Some(1)),
            window("unmapped", false, false, 0, Some(1)),
            window("other-workspace", true, false, 0, Some(2)),
            window("other-monitor", true, false, 1, Some(1)),
        ];
        assert_eq!(
            profile_matched_window_identifiers_for(&clients, &[monitor])
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["visible"]
        );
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

    #[test]
    fn doctor_and_hud_notification_include_ocr_backend_and_fallback_note() {
        let missing = PathBuf::from("/nonexistent/waytrans-doctor-test-models");
        let ocr = DynamicOcr::new(OcrBackendKind::Auto, false, false, Some(missing));
        assert_eq!(ocr.backend_name(), "tesseract");
        assert!(ocr.fallback_warning().is_some());

        let doctor_line = format_doctor_ocr_line(&ocr);
        assert!(
            doctor_line.starts_with("ocr: ") && doctor_line.contains("tesseract"),
            "doctor line must report active OCR backend; got: {doctor_line}"
        );

        let hud = format_live_hud_notification(
            1920,
            1080,
            "OpenAI",
            ocr.backend_name(),
            "ext-copy",
            ocr.fallback_warning(),
        );
        assert!(hud.contains("ocr:tesseract"), "HUD notification must name OCR backend: {hud}");
        assert!(
            hud.contains("tesseract fallback"),
            "HUD notification must note neural fallback when active: {hud}"
        );
    }

    #[test]
    fn doctor_ocr_fail_line_preserves_auto_fallback_warning() {
        let missing = PathBuf::from("/nonexistent/waytrans-doctor-fail-models");
        let ocr = DynamicOcr::new(OcrBackendKind::Auto, false, false, Some(missing));
        let line = format_doctor_ocr_status(
            ocr.backend_name(),
            Err("tesseract missing"),
            ocr.fallback_warning(),
        );
        assert!(
            line.starts_with("ocr: FAIL (tesseract: tesseract missing; "),
            "FAIL doctor line must include Auto fallback warning; got: {line}"
        );
        assert!(
            line.contains("meiki") && line.contains("onnx") && line.contains("tesseract"),
            "FAIL doctor line must name fallback backends; got: {line}"
        );
        assert_eq!(
            format_doctor_ocr_status("tesseract", Err("tesseract missing"), None),
            "ocr: FAIL (tesseract: tesseract missing)"
        );
    }

    fn test_overlay_item(
        pos_x: i32,
        pos_y: i32,
        width: i32,
        height: i32,
        source_rect: Rect,
    ) -> OverlayItem {
        OverlayItem {
            bg_patch: None,
            pos_x,
            pos_y,
            font_size: 16,
            max_width: width,
            est_height: height,
            actual_w: width,
            trans: "translated".to_string(),
            src_left_mon: source_rect.left,
            src_w: source_rect.width(),
            src_top_mon: source_rect.top,
            src_bottom_mon: source_rect.bottom,
            bg_rgba: None,
            bg_gradient: None,
            text_style: None,
            mask_mode: MaskMode::Ignore,
            is_speaker: false,
        }
    }

    struct RecordingOverlay {
        plans: Arc<std::sync::Mutex<Vec<RenderPlan>>>,
    }

    impl OverlayPresenter for RecordingOverlay {
        fn present(&mut self, plan: RenderPlan) -> waytrans_core::Result<Vec<Rect>> {
            self.plans.lock().unwrap().push(plan);
            Ok(Vec::new())
        }
    }

    #[test]
    fn resolve_overlay_policy_quarantines_composited_capture() {
        let scan_rect = Rect::from_xywh(0, 700, 1280, 380);
        assert_eq!(
            resolve_overlay_policy(
                CaptureTrust::CompositedIncludesOverlay,
                true,
                false,
                false,
                scan_rect,
            ),
            Ok(OverlayPolicy::NoOverlay)
        );
        assert_eq!(
            resolve_overlay_policy(
                CaptureTrust::CompositedIncludesOverlay,
                false,
                false,
                true,
                scan_rect,
            ),
            Ok(OverlayPolicy::NonOverlapping { scan_rect })
        );
        assert_eq!(
            resolve_overlay_policy(CaptureTrust::Isolated, false, false, false, scan_rect),
            Ok(OverlayPolicy::FullOverlay)
        );
        assert_eq!(
            resolve_overlay_policy(
                CaptureTrust::CompositedIncludesOverlay,
                false,
                true,
                false,
                scan_rect,
            ),
            Ok(OverlayPolicy::FullOverlay)
        );
        assert!(resolve_overlay_policy(
            CaptureTrust::CompositedIncludesOverlay,
            false,
            false,
            false,
            scan_rect,
        )
        .is_err());
    }

    #[test]
    fn non_overlapping_overlay_drops_items_intersecting_scan_rect() {
        let scan_rect = Rect::from_xywh(0, 500, 500, 100);
        let subtitle_outside =
            test_overlay_item(100, 100, 120, 40, Rect::from_xywh(100, 520, 120, 40));
        let cover_overlap =
            test_overlay_item(100, 520, 120, 40, Rect::from_xywh(100, 100, 120, 40));
        let mut inplace_source_overlap =
            test_overlay_item(100, 100, 120, 40, Rect::from_xywh(100, 520, 120, 40));
        inplace_source_overlap.mask_mode = MaskMode::InkPatch;
        let plans = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut overlay = NonOverlappingOverlay::new(
            RecordingOverlay {
                plans: Arc::clone(&plans),
            },
            scan_rect,
        );
        let plan = RenderPlan::visible(
            7,
            vec![
                subtitle_outside.clone(),
                cover_overlap,
                inplace_source_overlap,
            ],
            Vec::new(),
            (0, 0),
            Vec::new(),
        );
        overlay.present(plan).unwrap();
        {
            let recorded = plans.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].items, vec![subtitle_outside]);
            assert!(recorded[0].visible);
        }
        let all_overlap = RenderPlan::visible(
            8,
            vec![test_overlay_item(
                100,
                520,
                120,
                40,
                Rect::from_xywh(100, 520, 120, 40),
            )],
            Vec::new(),
            (0, 0),
            Vec::new(),
        );
        overlay.present(all_overlap).unwrap();
        let recorded = plans.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[1].items.is_empty());
        assert!(!recorded[1].visible);
    }

    #[test]
    fn noop_overlay_accepts_plans_without_wayland_surfaces() {
        let mut overlay = NoopOverlay;
        let plan = RenderPlan::visible(
            3,
            vec![test_overlay_item(
                20,
                40,
                120,
                40,
                Rect::from_xywh(20, 40, 120, 40),
            )],
            Vec::new(),
            (0, 0),
            Vec::new(),
        );
        let rects = overlay.present(plan).expect("noop overlay accepts plans");
        assert!(rects.is_empty());
        overlay.shutdown();
    }
}
