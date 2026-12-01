mod tray;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use tracing::{info, warn};
use waytrans_core::diff::{
    border_ring_signature, compute_image_signature, has_significant_change, region_patch_signature,
    sample_local_background_rgba,
};
use waytrans_core::layout::compute_smart_placement;
use waytrans_core::live::{
    LiveLoopState, PendingTranslationBlock, TranslationRequest, TranslationWorker,
};
use waytrans_core::tracking::{
    same_row_superset, StableReadTracker, StickySubtitle, SubtitleReconciler,
};
use waytrans_core::translator::{
    detect_block_roles_and_speakers, detect_local_ollama_model, find_profile_for_window,
    unload_local_ollama_model, TranslatorService,
};
use waytrans_core::{
    boxes_overlap, significant_overlap, DialogueBlock, DialogueTurn, Engine, Frame, OverlayItem,
    OverlayRenderer, OverlayStyle, Rect, ScreenCapture,
};
use waytrans_ocr::{read_blocks_from_frame, setup_japanese_models, TesseractOcr};

#[cfg(target_os = "linux")]
use waytrans_wayland::{
    check_capture_dependencies, copy_to_clipboard, get_active_monitor_geometry,
    get_active_window_identity, notify_fallback, select_region_slurp, GrimCapture,
    WaylandLayerOverlay,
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

impl From<CliStyle> for OverlayStyle {
    fn from(s: CliStyle) -> Self {
        match s {
            CliStyle::Above => OverlayStyle::Above,
            CliStyle::Inplace => OverlayStyle::Inplace,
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

const VERSION_STR: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("WAYTRANS_BUILD_ID"), ")");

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
    #[arg(long, default_value_t = 0.15)]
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
    #[arg(long, value_enum, default_value_t = CliStyle::Inplace)]
    style: CliStyle,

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
        env = "WAYTRANS_PROFILE",
        help = "Glossary profile name loaded from ~/.config/waytrans/profiles/<name>.json"
    )]
    profile: Option<String>,

    /// Disable system tray icon in live mode
    #[arg(long)]
    no_tray: bool,

    /// Stop any currently running live translation session
    #[arg(long)]
    stop_live: bool,

    /// Download high-accuracy Japanese OCR models into ~/.local/share/tessdata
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

fn intrusion_signature(
    style: OverlayStyle,
    sticky: &[StickySubtitle],
    raw_blocks: &[DialogueBlock],
) -> String {
    if style != OverlayStyle::Inplace || sticky.is_empty() || raw_blocks.is_empty() {
        return String::new();
    }
    let mut hits = Vec::new();
    for rb in raw_blocks {
        for s in sticky {
            let horiz_reach = if s.src_rect.height() >= 28 { 500 } else { 180 };
            if rb.top < s.src_rect.bottom + 12
                && rb.bottom > s.src_rect.top - 12
                && rb.left <= s.src_rect.right + horiz_reach
                && rb.right >= s.src_rect.left - 80
            {
                hits.push(format!(
                    "{}@{},{}",
                    rb.combined_text.trim(),
                    rb.left / 16,
                    rb.top / 16
                ));
                break;
            }
        }
    }
    hits.join("|")
}

fn inplace_border_unchanged(
    frame: &Frame,
    sub: &StickySubtitle,
    active_masks: &[Rect],
) -> bool {
    let Some(ref prev_sig) = sub.border_sig else {
        return false;
    };
    let Some(curr_sig) = border_ring_signature(frame, sub.src_rect, 20, active_masks) else {
        return false;
    };
    !has_significant_change(prev_sig, &curr_sig, 420, 14, 8)
}

fn source_patch_unchanged(frame: &Frame, sub: &StickySubtitle) -> bool {
    let Some(ref prev_sig) = sub.src_patch_sig else {
        return false;
    };
    let Some(curr_sig) = region_patch_signature(frame, sub.src_rect) else {
        return false;
    };
    !has_significant_change(prev_sig, &curr_sig, 200, 12, 6)
}

fn capture_unmasked_inplace_frame(
    capture: &mut dyn ScreenCapture,
    overlay: &mut dyn OverlayRenderer,
    sticky: &[StickySubtitle],
) -> Option<Frame> {
    if sticky.is_empty() {
        return capture.capture().ok();
    }
    let frame_before = capture.capture().ok()?;
    let pre_sigs: Vec<(&StickySubtitle, Vec<u8>)> = sticky
        .iter()
        .filter_map(|s| region_patch_signature(&frame_before, s.src_rect).map(|sig| (s, sig)))
        .collect();

    let _ = overlay.set_visible(false);
    let mut revealed_frame: Option<Frame> = None;
    for _ in 0..2 {
        thread::sleep(Duration::from_millis(25));
        let Ok(candidate) = capture.capture() else {
            continue;
        };
        if pre_sigs.is_empty()
            || pre_sigs.iter().any(|(s, pre_sig)| {
                region_patch_signature(&candidate, s.src_rect)
                    .map(|curr| has_significant_change(pre_sig, &curr, 120, 8, 3))
                    .unwrap_or(false)
            })
        {
            revealed_frame = Some(candidate);
            break;
        }
    }
    let _ = overlay.set_visible(true);
    revealed_frame
}

fn push_dialogue_history(
    dialogue_history: &mut Vec<DialogueTurn>,
    context_blocks: &[DialogueBlock],
    all_translated: &[String],
    viewport_height: i32,
) {
    let metas = detect_block_roles_and_speakers(context_blocks, viewport_height);
    for (meta, tr) in metas.iter().zip(all_translated.iter()) {
        if meta.role == "speaker" || meta.text.chars().count() < 4 || tr.trim().is_empty() {
            continue;
        }
        let already_last = dialogue_history
            .last()
            .map(|h| h.source == meta.text)
            .unwrap_or(false);
        let in_recent = dialogue_history
            .iter()
            .rev()
            .take(3)
            .any(|h| h.source == meta.text);
        if !already_last && !in_recent {
            dialogue_history.push(DialogueTurn {
                speaker: meta.speaker.clone(),
                source: meta.text.clone(),
                translation: tr.trim().to_string(),
            });
        }
    }
    if dialogue_history.len() > 10 {
        let drop_n = dialogue_history.len() - 10;
        dialogue_history.drain(0..drop_n);
    }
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

    let use_fullscreen = !args.region;
    if let Err(e) = check_capture_dependencies(!use_fullscreen) {
        notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
        let _ = fs::remove_file(&pid_path);
        return 1;
    }

    let ocr = TesseractOcr::new(true, true);
    if let Err(e) = ocr.check_available() {
        notify_fallback("Live Mode Error", &e.to_string(), "waytrans");
        let _ = fs::remove_file(&pid_path);
        return 1;
    }

    let (mon_x, mon_y, mon_w, mon_h) = get_active_monitor_geometry();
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

    let style: OverlayStyle = args.style.into();
    let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let engine_desc = match (&engine, &resolved_model) {
        (Engine::OpenAi, Some(m)) => format!("ollama:{m}"),
        _ => engine.as_str().to_string(),
    };
    let style_desc = match style {
        OverlayStyle::Above => "above original text (learning mode)",
        OverlayStyle::Inplace => "in-place overlay",
    };
    notify_fallback(
        "Game HUD Mode Active",
        &format!(
            "🎮 Monitoring ({scan_w}x{scan_h}) [{style_desc} | {engine_desc}].\nPress Super+Alt+L to stop."
        ),
        &format!("waytrans v{}", env!("CARGO_PKG_VERSION")),
    );

    let mut capture = GrimCapture::new(scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h);
    let mut overlay = match WaylandLayerOverlay::new(mon_w, mon_h, args.font_family.clone()) {
        Ok(o) => o,
        Err(e) => {
            notify_fallback("Overlay Error", &e.to_string(), "waytrans");
            let _ = fs::remove_file(&pid_path);
            return 1;
        }
    };

    let resolved_profile = args.profile.clone().or_else(|| {
        get_active_window_identity()
            .and_then(|(title, class)| find_profile_for_window(&title, &class, None))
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
    let translation_worker = TranslationWorker::spawn(Arc::clone(&translator));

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
        style: Arc::new(Mutex::new(style)),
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

    let mut tracker = StableReadTracker::new(2, 0.85);
    let reconciler = SubtitleReconciler::new(2);
    let mut sticky_subtitles: Vec<StickySubtitle> = Vec::new();
    let mut dialogue_history: Vec<DialogueTurn> = Vec::new();
    let mut active_mask_rects: Vec<Rect> = Vec::new();
    let mut last_raw_blocks: Vec<DialogueBlock> = Vec::new();
    let mut loop_state = LiveLoopState::new(style, Instant::now())
        .with_captures_own_overlay(capture.captures_own_overlay());

    let scan_offset = (scan_x - mon_x, scan_y - mon_y);

    while running.load(Ordering::SeqCst) {
        let is_enabled = tray_state.enabled.load(Ordering::Relaxed);
        if !is_enabled {
            if loop_state.pause() {
                translation_worker.cancel_below(loop_state.scene_gen);
                let _ = overlay.set_visible(false);
                if let Some(ref tg) = tray_guard {
                    tg.refresh();
                }
            }
            thread::sleep(Duration::from_millis(100));
            continue;
        } else if loop_state.resume() {
            let _ = overlay.set_visible(true);
            if let Some(ref tg) = tray_guard {
                tg.refresh();
            }
        }

        let current_style = *tray_state.style.lock().unwrap();
        if loop_state.set_style(current_style) {
            translation_worker.cancel_below(loop_state.scene_gen);
            sticky_subtitles.clear();
            active_mask_rects.clear();
            last_raw_blocks.clear();
        }
        let style = loop_state.active_style;

        let mut applied_async_translation = false;
        if let Some(resp) = translation_worker.try_recv_latest() {
            if resp.scene_gen == loop_state.scene_gen && resp.style == style {
                push_dialogue_history(
                    &mut dialogue_history,
                    &resp.context_blocks,
                    &resp.translations,
                    resp.viewport_height,
                );
                let mut any_failed = false;
                for pending in resp.new_blocks {
                    let trans = resp
                        .context_blocks
                        .iter()
                        .zip(resp.translations.iter())
                        .find(|(cb, _)| {
                            cb.combined_text == pending.block.combined_text
                                && cb.top == pending.block.top
                        })
                        .map(|(_, tr)| tr.as_str())
                        .unwrap_or("");
                    if trans.trim().is_empty() {
                        any_failed = true;
                        continue;
                    }
                    let (pos_x, pos_y, font_size, max_w, est_h) = compute_smart_placement(
                        &pending.block,
                        trans,
                        mon_w as i32,
                        mon_h as i32,
                        scan_offset,
                        style,
                    );
                    sticky_subtitles.retain(|s| {
                        !significant_overlap(s.src_rect, pending.block.rect(), 0.3)
                            && !same_row_superset(
                                s.src_rect,
                                pending.block.rect(),
                                &s.source_text,
                                &pending.block.combined_text,
                            )
                    });
                    sticky_subtitles.push(StickySubtitle {
                        source_text: pending.block.combined_text.clone(),
                        trans: trans.to_string(),
                        src_rect: pending.block.rect(),
                        pos_x,
                        pos_y,
                        font_size,
                        max_width: max_w,
                        est_height: est_h,
                        src_patch_sig: pending.patch_sig,
                        border_sig: pending.border_sig,
                        bg_rgba: pending.bg_rgba,
                        miss_count: 0,
                    });
                }
                loop_state.accept_translation(
                    resp.scene_gen,
                    any_failed,
                    !sticky_subtitles.is_empty(),
                    Instant::now(),
                );
                if !any_failed {
                    translator.save_persistent_cache();
                }
                applied_async_translation = true;
            }
        }

        let mut current_masks = if loop_state.should_mask_overlay() {
            active_mask_rects.clone()
        } else {
            Vec::new()
        };
        let now = Instant::now();
        let frame_opt = capture.capture().ok();
        if frame_opt.is_none() && !applied_async_translation {
            thread::sleep(loop_state.next_poll_delay(base_interval));
            continue;
        }

        let mut frame_changed = false;
        let mut maybe_frame = frame_opt;
        if let Some(ref frame) = maybe_frame {
            let img_sig = compute_image_signature(frame, &current_masks);
            frame_changed = loop_state
                .last_img_sig
                .as_ref()
                .map(|prev| has_significant_change(prev, &img_sig, 450, 12, 8))
                .unwrap_or(true);
            if !frame_changed && !loop_state.must_scan(now) && !applied_async_translation {
                thread::sleep(loop_state.next_poll_delay(base_interval));
                continue;
            }
            loop_state.last_img_sig = Some(img_sig);
        }

        let mut attempted_inplace_peek = false;
        let raw_blocks = if let Some(mut frame) = maybe_frame.take().filter(|_| frame_changed || loop_state.must_scan(now)) {
            let mut hid_for_inplace = false;
            if loop_state.should_peek_inplace(!sticky_subtitles.is_empty(), Instant::now())
                && !sticky_subtitles
                    .iter()
                    .all(|s| inplace_border_unchanged(&frame, s, &current_masks))
            {
                attempted_inplace_peek = true;
                if let Some(clean_frame) =
                    capture_unmasked_inplace_frame(&mut capture, &mut overlay, &sticky_subtitles)
                {
                    frame = clean_frame;
                    hid_for_inplace = true;
                    current_masks.clear();
                }
            }

            let build_ocr_masks = |masks: &[Rect]| -> Vec<Rect> {
                let mut out = masks.to_vec();
                if style == OverlayStyle::Inplace && !out.is_empty() {
                    for s in &sticky_subtitles {
                        out.push(s.src_rect);
                    }
                }
                out
            };

            let ocr_masks = if hid_for_inplace {
                Vec::new()
            } else {
                build_ocr_masks(&current_masks)
            };

            let mut raw_blocks = match read_blocks_from_frame(
                &ocr,
                &frame,
                &args.source,
                effective_psm,
                &ocr_masks,
                30.0,
                62.0,
            ) {
                Ok(b) => b,
                Err(e) => {
                    warn!("OCR failed: {e}");
                    thread::sleep(loop_state.next_poll_delay(base_interval));
                    continue;
                }
            };

            let (mut stable_blocks, mut p_scan) = tracker.update(&raw_blocks, |b| {
                let txt = b.combined_text.trim();
                txt.chars().count() >= 4
                    && translator.is_translation_cached(txt, &args.source, &args.target)
            });

            let mut rec = reconciler.reconcile(
                &sticky_subtitles,
                &raw_blocks,
                &stable_blocks,
                if loop_state.should_mask_overlay()
                    && !hid_for_inplace
                    && style == OverlayStyle::Inplace
                {
                    Some(|s: &StickySubtitle| inplace_border_unchanged(&frame, s, &current_masks))
                } else {
                    None
                },
                Some(|s: &StickySubtitle| source_patch_unchanged(&frame, s)),
                Some(|s: &StickySubtitle| region_patch_signature(&frame, s.src_rect)),
            );

            let intr_sig = intrusion_signature(style, &sticky_subtitles, &raw_blocks);
            if loop_state.should_mask_overlay()
                && !hid_for_inplace
                && !intr_sig.is_empty()
                && (intr_sig != loop_state.last_intrusion_sig
                    || Instant::now() >= loop_state.next_inplace_peek_at)
            {
                loop_state.last_intrusion_sig = intr_sig;
                attempted_inplace_peek = true;
                if let Some(clean_frame) =
                    capture_unmasked_inplace_frame(&mut capture, &mut overlay, &sticky_subtitles)
                {
                    frame = clean_frame;
                    current_masks.clear();
                    if let Ok(rb) = read_blocks_from_frame(
                        &ocr,
                        &frame,
                        &args.source,
                        effective_psm,
                        &[],
                        30.0,
                        62.0,
                    ) {
                        raw_blocks = rb;
                        let (sb, p2) = tracker.update(&raw_blocks, |b| {
                            let txt = b.combined_text.trim();
                            txt.chars().count() >= 4
                                && translator.is_translation_cached(txt, &args.source, &args.target)
                        });
                        stable_blocks = sb;
                        p_scan = p2;
                        rec = reconciler.reconcile(
                            &sticky_subtitles,
                            &raw_blocks,
                            &stable_blocks,
                            None::<fn(&StickySubtitle) -> bool>,
                            Some(|s: &StickySubtitle| source_patch_unchanged(&frame, s)),
                            Some(|s: &StickySubtitle| region_patch_signature(&frame, s.src_rect)),
                        );
                    }
                }
            }

            sticky_subtitles = rec.surviving;
            if rec.removed_any
                || (sticky_subtitles.is_empty()
                    && raw_blocks.is_empty()
                    && loop_state.in_flight_key.is_some())
            {
                loop_state.on_scene_cleared();
                translation_worker.cancel_below(loop_state.scene_gen);
            }

            if !rec.new_blocks.is_empty() {
                let request_sig: String = rec
                    .new_blocks
                    .iter()
                    .map(|b| format!("{}@{}", b.combined_text, b.top))
                    .collect::<Vec<_>>()
                    .join("|");
                if let Some(scene_gen) = loop_state.begin_translation(request_sig) {
                    let context_blocks = if stable_blocks.len() >= rec.new_blocks.len() {
                        stable_blocks.clone()
                    } else {
                        rec.new_blocks.clone()
                    };
                    let pending_blocks: Vec<PendingTranslationBlock> = rec
                        .new_blocks
                        .iter()
                        .map(|block| PendingTranslationBlock {
                            patch_sig: region_patch_signature(&frame, block.rect()),
                            border_sig: if loop_state.should_mask_overlay()
                                && style == OverlayStyle::Inplace
                            {
                                border_ring_signature(&frame, block.rect(), 20, &[])
                            } else {
                                None
                            },
                            bg_rgba: sample_local_background_rgba(&frame, block.rect()),
                            block: block.clone(),
                        })
                        .collect();
                    translation_worker.submit(TranslationRequest {
                        scene_gen,
                        context_blocks,
                        new_blocks: pending_blocks,
                        viewport_height: scan_h as i32,
                        dialogue_history: dialogue_history.clone(),
                        source_lang: args.source.clone(),
                        target_lang: args.target.clone(),
                        style,
                    });
                }
            }

            loop_state.update_after_reconcile(
                p_scan,
                rec.needs_followup_scan,
                !sticky_subtitles.is_empty(),
            );
            last_raw_blocks = raw_blocks.clone();
            raw_blocks
        } else {
            last_raw_blocks.clone()
        };

        let mut source_obstacles: Vec<Rect> = sticky_subtitles
            .iter()
            .map(|s| {
                Rect::from_xywh(
                    scan_offset.0 + s.src_rect.left,
                    scan_offset.1 + s.src_rect.top,
                    s.src_rect.width(),
                    s.src_rect.height(),
                )
            })
            .collect();
        for rb in &raw_blocks {
            source_obstacles.push(Rect::from_xywh(
                scan_offset.0 + rb.left,
                scan_offset.1 + rb.top,
                rb.width(),
                rb.height(),
            ));
        }

        let mask_hits_source = style == OverlayStyle::Above
            && !current_masks.is_empty()
            && current_masks
                .iter()
                .any(|&m| raw_blocks.iter().any(|rb| boxes_overlap(m, rb.rect(), 12)));

        let text_sig: String = sticky_subtitles
            .iter()
            .map(|s| format!("{}@{},{}:{}", s.source_text, s.pos_x / 8, s.pos_y / 8, s.trans))
            .collect::<Vec<_>>()
            .join("|");

        if text_sig == loop_state.last_text_hash && !mask_hits_source {
            if attempted_inplace_peek {
                thread::sleep(Duration::from_millis(85));
                if let Ok(post_frame) = capture.capture() {
                    loop_state.last_img_sig =
                        Some(compute_image_signature(&post_frame, &active_mask_rects));
                    if style == OverlayStyle::Inplace {
                        for s in &mut sticky_subtitles {
                            s.border_sig = border_ring_signature(
                                &post_frame,
                                s.src_rect,
                                20,
                                &active_mask_rects,
                            );
                        }
                    }
                }
                loop_state.record_peek_backoff(Instant::now());
            }
            thread::sleep(loop_state.next_poll_delay(base_interval));
            continue;
        }

        if mask_hits_source {
            loop_state.needs_followup_scan = true;
        }
        loop_state.last_text_hash = text_sig;
        loop_state.record_render_committed(Instant::now(), !sticky_subtitles.is_empty());

        let mut items_to_render: Vec<OverlayItem> = sticky_subtitles
            .iter()
            .map(|s| OverlayItem {
                pos_x: s.pos_x,
                pos_y: s.pos_y,
                font_size: s.font_size,
                max_width: s.max_width,
                est_height: s.est_height,
                actual_w: s.max_width,
                trans: s.trans.clone(),
                src_left_mon: scan_offset.0 + s.src_rect.left,
                src_w: s.src_rect.width(),
                src_top_mon: scan_offset.1 + s.src_rect.top,
                src_bottom_mon: scan_offset.1 + s.src_rect.bottom,
                bg_rgba: s.bg_rgba,
            })
            .collect();

        let prev_mask_count = current_masks.len();
        if let Ok(new_masks) =
            overlay.update_subtitles(&mut items_to_render, &source_obstacles, style, scan_offset)
        {
            if loop_state.should_mask_overlay() {
                active_mask_rects = new_masks;
            }
        }

        if let Some(settle_delay) = loop_state.post_render_settle_delay() {
            thread::sleep(settle_delay);
            if let Ok(post_frame) = capture.capture() {
                loop_state.last_img_sig =
                    Some(compute_image_signature(&post_frame, &active_mask_rects));
                if style == OverlayStyle::Inplace {
                    for s in &mut sticky_subtitles {
                        s.border_sig =
                            border_ring_signature(&post_frame, s.src_rect, 20, &active_mask_rects);
                    }
                }
            }
            if active_mask_rects.len() < prev_mask_count {
                loop_state.needs_followup_scan = true;
            }
        }

        thread::sleep(loop_state.next_poll_delay(base_interval));
    }

    translation_worker.signal_shutdown();
    overlay.shutdown();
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
    let (mon_x, mon_y, mon_w, mon_h) = get_active_monitor_geometry();
    let mut capture = GrimCapture::new(rx, ry, rw, rh, mon_x, mon_y, mon_w, mon_h);
    let frame = match capture.capture() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Capture error: {e}");
            return 1;
        }
    };

    let ocr = TesseractOcr::new(false, false);
    let blocks = match read_blocks_from_frame(&ocr, &frame, &args.source, args.psm, &[], 45.0, 62.0) {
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
    let resolved_profile = args.profile.clone().or_else(|| {
        get_active_window_identity()
            .and_then(|(title, class)| find_profile_for_window(&title, &class, None))
    });
    let (engine, resolved_api_url, resolved_model) =
        resolve_engine_and_model(args.engine, args.api_url.clone(), args.model.clone());
    let translator = TranslatorService::new(
        engine,
        resolved_api_url.clone(),
        resolved_model.clone(),
        None,
    )
    .with_profile(resolved_profile);
    let translated = match translator.translate_single(&source_text, &args.source, &args.target) {
        Ok(t) if !t.trim().is_empty() => t,
        Ok(_) => {
            notify_fallback(&source_text, "Translation returned empty result.", "waytrans");
            return 0;
        }
        Err(e) => {
            eprintln!("Translation error: {e}");
            notify_fallback("Translation Error", &e.to_string(), "waytrans");
            return 1;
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
        if let Ok(mut overlay) = WaylandLayerOverlay::new(mon_w, mon_h, args.font_family.clone()) {
            let mut items = vec![OverlayItem {
                pos_x: (rx - mon_x).max(8),
                pos_y: (ry - mon_y).max(8),
                font_size: 16,
                max_width: rw.min(850) as i32,
                est_height: 40,
                actual_w: rw.min(850) as i32,
                trans: translated,
                src_left_mon: rx - mon_x,
                src_w: rw as i32,
                src_top_mon: ry - mon_y,
                src_bottom_mon: (ry - mon_y) + rh as i32,
                bg_rgba: None,
            }];
            let _ = overlay.update_subtitles(&mut items, &[], OverlayStyle::Inplace, (rx - mon_x, ry - mon_y));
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

#[cfg(not(target_os = "linux"))]
fn run_live_loop(_args: &Args) -> i32 {
    eprintln!("Windows live capture/overlay backend is not yet implemented.");
    1
}

#[cfg(not(target_os = "linux"))]
fn run_oneshot(_args: &Args) -> i32 {
    eprintln!("Windows oneshot capture/overlay backend is not yet implemented.");
    1
}

#[cfg(not(target_os = "linux"))]
fn stop_live() -> bool {
    false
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

    let filter = if args.verbose {
        "debug"
    } else {
        "warn"
    };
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
        if let Err(e) = setup_japanese_models() {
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
