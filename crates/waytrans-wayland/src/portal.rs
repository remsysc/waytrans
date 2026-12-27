use std::fs;
use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::param::ParamType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{Pod, Value};
use spa::utils::{Direction, Fraction, Rectangle, SpaTypes};
use tracing::{debug, info, warn};
use waytrans_core::{Frame, Rect, Result, ScreenCapture, WaytransError};

use crate::capture::{
    compute_hypr_occluding_rects, disambiguate_hypr_window_visually, get_monitor_for_point,
    locate_region_with_grim, match_hypr_window_for_stream, query_hypr_monitors_info,
    query_hypr_windows_info, query_monitor_snapshot_targets, HyprMonitorInfo, HyprWindowInfo,
    MonitorSnapshotTarget, OutputGeometry,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWindowGeometry {
    pub window_rect: (i32, i32, u32, u32),
    pub monitor_rect: Option<(i32, i32, u32, u32)>,
    pub monitor_name: Option<String>,
    pub tracked_hypr_address: Option<String>,
}

fn resolve_portal_fallback_geometry<G>(
    stream_w: u32,
    stream_h: u32,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
    allow_origin: bool,
    monitor_for_point: G,
) -> Option<ResolvedWindowGeometry>
where
    G: FnOnce(i32, i32) -> Option<OutputGeometry>,
{
    let (px, py) = portal_position.filter(|p| allow_origin || *p != (0, 0))?;
    let (ww, wh) = portal_size
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| (w as u32, h as u32))
        .unwrap_or((stream_w, stream_h));
    let mon = monitor_for_point(
        px.saturating_add((ww / 2) as i32),
        py.saturating_add((wh / 2) as i32),
    );
    Some(ResolvedWindowGeometry {
        window_rect: (px, py, ww, wh),
        monitor_rect: mon.as_ref().map(|m| (m.x, m.y, m.width, m.height)),
        monitor_name: mon.and_then(|m| m.name),
        tracked_hypr_address: None,
    })
}

pub fn resolve_window_geometry_for_stream<F, G>(
    stream_w: u32,
    stream_h: u32,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
    clients: &[HyprWindowInfo],
    monitors: &[HyprMonitorInfo],
    tracked_hypr_address: Option<&str>,
    disambiguate: F,
    monitor_for_point: G,
) -> Option<ResolvedWindowGeometry>
where
    F: FnOnce(&[HyprWindowInfo]) -> Option<HyprWindowInfo>,
    G: FnOnce(i32, i32) -> Option<OutputGeometry>,
{
    if !clients.is_empty() {
        let mut candidates = match_hypr_window_for_stream(
            clients,
            monitors,
            stream_w,
            stream_h,
            tracked_hypr_address,
        );
        if candidates.is_empty() && tracked_hypr_address.is_some() {
            candidates =
                match_hypr_window_for_stream(clients, monitors, stream_w, stream_h, None);
        }
        let win = match candidates.len() {
            0 => None,
            1 => candidates.first().cloned(),
            _ => disambiguate(&candidates).or_else(|| candidates.first().cloned()),
        };
        if let Some(win) = win {
            let mon = monitors
                .iter()
                .find(|m| m.id == win.monitor_id)
                .map(|m| ((m.x, m.y, m.logical_width, m.logical_height), m.name.clone()))
                .or_else(|| {
                    monitor_for_point(
                        win.x.saturating_add((win.width / 2) as i32),
                        win.y.saturating_add((win.height / 2) as i32),
                    )
                    .map(|m| ((m.x, m.y, m.width, m.height), m.name))
                });
            return Some(ResolvedWindowGeometry {
                window_rect: (win.x, win.y, win.width, win.height),
                monitor_rect: mon.as_ref().map(|v| v.0),
                monitor_name: mon.and_then(|v| v.1),
                tracked_hypr_address: Some(win.address),
            });
        }
    }
    resolve_portal_fallback_geometry(
        stream_w,
        stream_h,
        portal_position,
        portal_size,
        clients.is_empty(),
        monitor_for_point,
    )
}

pub fn resolve_virtual_geometry_for_stream<F, G>(
    stream_w: u32,
    stream_h: u32,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
    monitors: &[MonitorSnapshotTarget],
    locate_visually: F,
    monitor_for_point: G,
) -> Option<ResolvedWindowGeometry>
where
    F: FnOnce(
        &[MonitorSnapshotTarget],
    ) -> Option<((i32, i32, u32, u32), (i32, i32, u32, u32), Option<String>)>,
    G: FnOnce(i32, i32) -> Option<OutputGeometry>,
{
    if let Some(resolved) = resolve_portal_fallback_geometry(
        stream_w,
        stream_h,
        portal_position,
        portal_size,
        false,
        monitor_for_point,
    ) {
        return Some(resolved);
    }
    if let Some((region_rect, mon_rect, mon_name)) = locate_visually(monitors) {
        return Some(ResolvedWindowGeometry {
            window_rect: region_rect,
            monitor_rect: Some(mon_rect),
            monitor_name: mon_name,
            tracked_hypr_address: None,
        });
    }
    let mut matching_monitors = monitors.iter().filter(|m| {
        let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
        let logical_match =
            m.logical_width.abs_diff(stream_w) <= 2 && m.logical_height.abs_diff(stream_h) <= 2;
        let scaled_w = (m.logical_width as f64 * scale).round().max(1.0) as u32;
        let scaled_h = (m.logical_height as f64 * scale).round().max(1.0) as u32;
        let scaled_match = scaled_w.abs_diff(stream_w) <= 2 && scaled_h.abs_diff(stream_h) <= 2;
        logical_match || scaled_match
    });
    if let (Some(mon), None) = (matching_monitors.next(), matching_monitors.next()) {
        let mon_rect = (mon.x, mon.y, mon.logical_width, mon.logical_height);
        return Some(ResolvedWindowGeometry {
            window_rect: mon_rect,
            monitor_rect: Some(mon_rect),
            monitor_name: mon.name.clone(),
            tracked_hypr_address: None,
        });
    }
    None
}

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const CAPTURE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const RESTORE_TOKEN_FILENAME: &str = "portal_restore_token";

/// Uncompressed PipeWire video pixel formats supported at the capture boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
    Rgb,
    Bgr,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Bgrx | PixelFormat::Bgra | PixelFormat::Rgbx | PixelFormat::Rgba => 4,
            PixelFormat::Rgb | PixelFormat::Bgr => 3,
        }
    }

    fn from_spa(fmt: VideoFormat) -> Option<Self> {
        match fmt {
            VideoFormat::BGRx => Some(PixelFormat::Bgrx),
            VideoFormat::BGRA => Some(PixelFormat::Bgra),
            VideoFormat::RGBx => Some(PixelFormat::Rgbx),
            VideoFormat::RGBA => Some(PixelFormat::Rgba),
            VideoFormat::RGB => Some(PixelFormat::Rgb),
            VideoFormat::BGR => Some(PixelFormat::Bgr),
            _ => None,
        }
    }
}

/// Axis-aligned sub-rectangle in stream pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Lifecycle state of the PipeWire capture stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalStreamState {
    Starting,
    Running,
    Disconnected(String),
    Stopped,
}

/// Map a logical scan region within a logical monitor into clamped pixel bounds inside a stream.
pub fn compute_proportional_crop(
    stream_w: u32,
    stream_h: u32,
    scan_rect: (i32, i32, u32, u32),
    mon_rect: (i32, i32, u32, u32),
) -> CropRect {
    let sw = stream_w.max(1);
    let sh = stream_h.max(1);
    let (scan_x, scan_y, scan_w, scan_h) = scan_rect;
    let (mon_x, mon_y, mon_w, mon_h) = mon_rect;

    if mon_w == 0 || mon_h == 0 || scan_w == 0 || scan_h == 0 {
        return CropRect {
            x: 0,
            y: 0,
            width: sw,
            height: sh,
        };
    }

    let rel_x = (scan_x - mon_x).max(0) as u64;
    let rel_y = (scan_y - mon_y).max(0) as u64;
    let rel_w = scan_w as u64;
    let rel_h = scan_h as u64;
    let mw = mon_w as u64;
    let mh = mon_h as u64;

    if rel_x == 0 && rel_y == 0 && rel_w >= mw && rel_h >= mh {
        return CropRect {
            x: 0,
            y: 0,
            width: sw,
            height: sh,
        };
    }

    let x = ((rel_x * sw as u64) / mw).min((sw - 1) as u64) as u32;
    let y = ((rel_y * sh as u64) / mh).min((sh - 1) as u64) as u32;
    let max_w = sw - x;
    let max_h = sh - y;
    let width = ((rel_w * sw as u64 + mw / 2) / mw).clamp(1, max_w as u64) as u32;
    let height = ((rel_h * sh as u64 + mh / 2) / mh).clamp(1, max_h as u64) as u32;

    CropRect {
        x,
        y,
        width,
        height,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortalCropPlan {
    pub crop: CropRect,
    pub target_size: Option<(u32, u32)>,
    pub effective_scan: (i32, i32, u32, u32),
    pub effective_mon: (i32, i32, u32, u32),
}

pub fn intersect_rect(
    a: (i32, i32, u32, u32),
    b: (i32, i32, u32, u32),
) -> Option<(i32, i32, u32, u32)> {
    let a_right = a.0.saturating_add(a.2.min(i32::MAX as u32) as i32);
    let a_bottom = a.1.saturating_add(a.3.min(i32::MAX as u32) as i32);
    let b_right = b.0.saturating_add(b.2.min(i32::MAX as u32) as i32);
    let b_bottom = b.1.saturating_add(b.3.min(i32::MAX as u32) as i32);
    let left = a.0.max(b.0);
    let top = a.1.max(b.1);
    let right = a_right.min(b_right);
    let bottom = a_bottom.min(b_bottom);
    if right > left && bottom > top {
        Some((left, top, (right - left) as u32, (bottom - top) as u32))
    } else {
        None
    }
}

pub fn resolve_portal_crop_and_geometry(
    source_type: Option<SourceType>,
    stream_w: u32,
    stream_h: u32,
    requested_scan: (i32, i32, u32, u32),
    initial_mon: (i32, i32, u32, u32),
    window_rect: Option<(i32, i32, u32, u32)>,
    window_mon_rect: Option<(i32, i32, u32, u32)>,
) -> PortalCropPlan {
    if matches!(source_type, Some(SourceType::WINDOW | SourceType::VIRTUAL)) {
        if let Some(win_rect) = window_rect.filter(|r| r.2 > 0 && r.3 > 0) {
            let effective_mon = window_mon_rect.unwrap_or(initial_mon);
            let effective_scan = if requested_scan == initial_mon {
                intersect_rect(win_rect, effective_mon).unwrap_or(win_rect)
            } else {
                intersect_rect(requested_scan, win_rect)
                    .or_else(|| intersect_rect(win_rect, effective_mon))
                    .unwrap_or(win_rect)
            };
            let crop = compute_proportional_crop(stream_w, stream_h, effective_scan, win_rect);
            return PortalCropPlan {
                crop,
                target_size: Some((effective_scan.2, effective_scan.3)),
                effective_scan,
                effective_mon,
            };
        }
    }
    let (crop, target_size) =
        compute_source_crop(source_type, stream_w, stream_h, requested_scan, initial_mon);
    PortalCropPlan {
        crop,
        target_size,
        effective_scan: requested_scan,
        effective_mon: initial_mon,
    }
}

pub fn compute_source_crop(
    source_type: Option<SourceType>,
    stream_w: u32,
    stream_h: u32,
    scan_rect: (i32, i32, u32, u32),
    mon_rect: (i32, i32, u32, u32),
) -> (CropRect, Option<(u32, u32)>) {
    let covers_full_monitor = stream_w >= mon_rect.2 && stream_h >= mon_rect.3;
    if matches!(source_type, Some(SourceType::WINDOW | SourceType::VIRTUAL)) && !covers_full_monitor {
        let crop = CropRect {
            x: 0,
            y: 0,
            width: stream_w,
            height: stream_h,
        };
        (crop, None)
    } else {
        let crop = compute_proportional_crop(stream_w, stream_h, scan_rect, mon_rect);
        (crop, Some((scan_rect.2, scan_rect.3)))
    }
}

/// Convert a raw PipeWire video buffer into a packed RGB24 `Frame`, cropping to `crop`
/// and optionally scaling to `target_size` when physical stream size differs from logical size.
pub fn convert_and_crop_to_rgb24(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: usize,
    format: PixelFormat,
    crop: CropRect,
    target_size: Option<(u32, u32)>,
) -> Result<Frame> {
    if src_w == 0 || src_h == 0 {
        return Err(WaytransError::Capture(
            "Portal frame has zero dimensions".into(),
        ));
    }
    if crop.width == 0 || crop.height == 0 {
        return Err(WaytransError::Capture(
            "Portal crop rectangle has zero dimensions".into(),
        ));
    }
    if crop.x.saturating_add(crop.width) > src_w || crop.y.saturating_add(crop.height) > src_h {
        return Err(WaytransError::Capture(format!(
            "Crop ({},{} {}x{}) exceeds frame bounds ({}x{})",
            crop.x, crop.y, crop.width, crop.height, src_w, src_h
        )));
    }

    let bpp = format.bytes_per_pixel();
    let min_stride = (src_w as usize)
        .checked_mul(bpp)
        .ok_or_else(|| WaytransError::Capture("Frame row stride overflow".into()))?;
    let effective_stride = if stride == 0 { min_stride } else { stride };
    if effective_stride < min_stride {
        return Err(WaytransError::Capture(format!(
            "Buffer stride ({effective_stride}) smaller than row width ({min_stride})"
        )));
    }

    let last_row = (crop.y + crop.height - 1) as usize;
    let required_bytes = last_row
        .checked_mul(effective_stride)
        .and_then(|base| base.checked_add(((crop.x + crop.width) as usize) * bpp))
        .ok_or_else(|| WaytransError::Capture("Frame buffer size overflow".into()))?;
    if src.len() < required_bytes {
        return Err(WaytransError::Capture(format!(
            "Truncated portal frame buffer: got {} bytes, need at least {}",
            src.len(),
            required_bytes
        )));
    }

    let (out_w, out_h) = match target_size {
        Some((tw, th)) if tw > 0 && th > 0 => (tw, th),
        _ => (crop.width, crop.height),
    };

    let mut rgb = vec![0u8; (out_w as usize) * (out_h as usize) * 3];

    if out_w == crop.width && out_h == crop.height {
        let mut dst_idx = 0usize;
        for row in 0..crop.height {
            let row_start = ((crop.y + row) as usize) * effective_stride + (crop.x as usize) * bpp;
            for col in 0..crop.width as usize {
                let p = row_start + col * bpp;
                let (r, g, b) = decode_pixel(src, p, format);
                rgb[dst_idx] = r;
                rgb[dst_idx + 1] = g;
                rgb[dst_idx + 2] = b;
                dst_idx += 3;
            }
        }
    } else {
        let mut dst_idx = 0usize;
        for dy in 0..out_h {
            let sy = crop.y + ((dy as u64 * crop.height as u64) / out_h as u64) as u32;
            let row_base = (sy as usize) * effective_stride;
            for dx in 0..out_w {
                let sx = crop.x + ((dx as u64 * crop.width as u64) / out_w as u64) as u32;
                let p = row_base + (sx as usize) * bpp;
                let (r, g, b) = decode_pixel(src, p, format);
                rgb[dst_idx] = r;
                rgb[dst_idx + 1] = g;
                rgb[dst_idx + 2] = b;
                dst_idx += 3;
            }
        }
    }

    Ok(Frame::new(out_w, out_h, rgb))
}

#[inline]
fn decode_pixel(src: &[u8], idx: usize, format: PixelFormat) -> (u8, u8, u8) {
    match format {
        PixelFormat::Bgrx | PixelFormat::Bgra | PixelFormat::Bgr => {
            (src[idx + 2], src[idx + 1], src[idx])
        }
        PixelFormat::Rgbx | PixelFormat::Rgba | PixelFormat::Rgb => {
            (src[idx], src[idx + 1], src[idx + 2])
        }
    }
}

pub fn default_restore_token_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("waytrans")
        .join(RESTORE_TOKEN_FILENAME)
}

pub fn load_restore_token_from(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn save_restore_token_to(path: &Path, token: &str) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, trimmed)?;
    Ok(())
}

pub fn clear_restore_token_at(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn negotiate_with_token_retry<T, F>(
    restore_token_path: &Path,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut(Option<&str>) -> Result<T>,
{
    let saved_token = load_restore_token_from(restore_token_path);
    match attempt(saved_token.as_deref()) {
        Ok(val) => Ok(val),
        Err(err) if saved_token.is_some() => {
            warn!(
                "Portal SelectSources with restore token failed ({err}); clearing cached token and retrying"
            );
            clear_restore_token_at(restore_token_path);
            attempt(None)
        }
        Err(err) => Err(err),
    }
}

struct StreamSlot {
    state: PortalStreamState,
    latest_frame: Option<Frame>,
    effective_scan: (i32, i32, u32, u32),
    effective_mon: (i32, i32, u32, u32),
    effective_mon_name: Option<String>,
    occluding_rects: Vec<Rect>,
    target_window_focused: bool,
    frame_seq: u64,
}

impl StreamSlot {
    fn new(scan_rect: (i32, i32, u32, u32), mon_rect: (i32, i32, u32, u32)) -> Self {
        Self {
            state: PortalStreamState::Starting,
            latest_frame: None,
            effective_scan: scan_rect,
            effective_mon: mon_rect,
            effective_mon_name: None,
            occluding_rects: Vec::new(),
            target_window_focused: true,
            frame_seq: 0,
        }
    }
}

struct PortalNegotiation {
    session: Session<Screencast>,
    fd: OwnedFd,
    node_id: u32,
    source_type: Option<SourceType>,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
}

pub fn portal_stream_captures_own_overlay(source_type: Option<SourceType>) -> bool {
    source_type != Some(SourceType::WINDOW)
}

fn negotiate_portal_session(restore_token_path: &Path) -> Result<PortalNegotiation> {
    negotiate_with_token_retry(restore_token_path, |token| {
        negotiate_portal_session_with_token(restore_token_path, token)
    })
}

fn negotiate_portal_session_with_token(
    restore_token_path: &Path,
    saved_token: Option<&str>,
) -> Result<PortalNegotiation> {
    let token_owned = saved_token.map(str::to_string);
    futures_lite::future::block_on(async move {
        let proxy = Screencast::new()
            .await
            .map_err(|e| WaytransError::Capture(format!("ScreenCast portal unavailable: {e}")))?;

        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(|e| WaytransError::Capture(format!("Failed to create portal session: {e}")))?;

        let mut select_opts = SelectSourcesOptions::default()
            .set_sources(SourceType::WINDOW | SourceType::MONITOR)
            .set_multiple(false)
            .set_cursor_mode(CursorMode::HIDDEN)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        if let Some(ref token) = token_owned {
            select_opts = select_opts.set_restore_token(token.as_str());
        }

        proxy
            .select_sources(&session, select_opts)
            .await
            .and_then(|req| req.response())
            .map_err(|e| WaytransError::Capture(format!("Portal SelectSources failed: {e}")))?;

        let streams = proxy
            .start(&session, None, StartCastOptions::default())
            .await
            .and_then(|req| req.response())
            .map_err(|e| WaytransError::Capture(format!("Portal Start failed: {e}")))?;

        if let Some(token) = streams.restore_token() {
            if let Err(e) = save_restore_token_to(restore_token_path, token) {
                warn!("Failed to persist portal restore token: {e}");
            }
        }

        let stream = streams
            .streams()
            .first()
            .ok_or_else(|| WaytransError::Capture("Portal returned no PipeWire streams".into()))?;
        let node_id = stream.pipe_wire_node_id();
        let source_type = stream.source_type();
        let portal_position = stream.position();
        let portal_size = stream.size();

        let fd = proxy
            .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
            .await
            .map_err(|e| WaytransError::Capture(format!("Failed to open PipeWire remote: {e}")))?;

        Ok(PortalNegotiation {
            session,
            fd,
            node_id,
            source_type,
            portal_position,
            portal_size,
        })
    })
}

struct StreamCallbackData {
    format: VideoInfoRaw,
    pixel_format: Option<PixelFormat>,
    source_type: Option<SourceType>,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
    tracked_hypr_address: Option<String>,
    resolved_window: Option<(i32, i32, u32, u32)>,
    resolved_mon: Option<(i32, i32, u32, u32)>,
    resolved_mon_name: Option<String>,
    occluding_rects: Vec<Rect>,
    target_window_focused: bool,
    last_geom_refresh: Option<Instant>,
    last_stream_size: (u32, u32),
    warned_missing_window_geom: bool,
    scan_rect: (i32, i32, u32, u32),
    mon_rect: (i32, i32, u32, u32),
    shared: Arc<(Mutex<StreamSlot>, Condvar)>,
}

fn run_pipewire_loop(
    fd: OwnedFd,
    node_id: u32,
    source_type: Option<SourceType>,
    portal_position: Option<(i32, i32)>,
    portal_size: Option<(i32, i32)>,
    scan_rect: (i32, i32, u32, u32),
    mon_rect: (i32, i32, u32, u32),
    quit_rx: pw::channel::Receiver<()>,
    shared: Arc<(Mutex<StreamSlot>, Condvar)>,
) {
    pw::init();

    let result = (|| -> std::result::Result<(), pw::Error> {
        let mainloop = pw::main_loop::MainLoopRc::new(None)?;
        let context = pw::context::ContextRc::new(&mainloop, None)?;
        let core = context.connect_fd_rc(fd, None)?;

        let quit_loop = mainloop.clone();
        let _quit_attached = quit_rx.attach(mainloop.loop_(), move |_| {
            quit_loop.quit();
        });

        let stream = pw::stream::StreamBox::new(
            &core,
            "waytrans-capture",
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )?;

        let data = StreamCallbackData {
            format: VideoInfoRaw::default(),
            pixel_format: None,
            source_type,
            portal_position,
            portal_size,
            tracked_hypr_address: None,
            resolved_window: None,
            resolved_mon: None,
            resolved_mon_name: None,
            occluding_rects: Vec::new(),
            target_window_focused: true,
            last_geom_refresh: None,
            last_stream_size: (0, 0),
            warned_missing_window_geom: false,
            scan_rect,
            mon_rect,
            shared: Arc::clone(&shared),
        };

        let _listener = stream
            .add_local_listener_with_user_data(data)
            .state_changed(|_, user_data, old, new| {
                debug!("PipeWire stream state: {:?} -> {:?}", old, new);
                let (lock, cvar) = &*user_data.shared;
                let mut slot = lock.lock().unwrap();
                match new {
                    pw::stream::StreamState::Streaming => {
                        slot.state = PortalStreamState::Running;
                        cvar.notify_all();
                    }
                    pw::stream::StreamState::Error(msg) => {
                        slot.state = PortalStreamState::Disconnected(msg.to_string());
                        cvar.notify_all();
                    }
                    pw::stream::StreamState::Unconnected
                        if matches!(slot.state, PortalStreamState::Running) =>
                    {
                        slot.state =
                            PortalStreamState::Disconnected("PipeWire stream disconnected".into());
                        cvar.notify_all();
                    }
                    _ => {}
                }
            })
            .param_changed(|_, user_data, id, param| {
                let Some(param) = param else {
                    return;
                };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Ok((media_type, media_subtype)) =
                    spa::param::format_utils::parse_format(param)
                else {
                    return;
                };
                if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                    return;
                }
                if user_data.format.parse(param).is_ok() {
                    let fmt = user_data.format.format();
                    user_data.pixel_format = PixelFormat::from_spa(fmt);
                    let size = user_data.format.size();
                    debug!(
                        "PipeWire format negotiated: {:?} {}x{}",
                        fmt, size.width, size.height
                    );
                }
            })
            .process(|stream, user_data| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(pixel_format) = user_data.pixel_format else {
                    return;
                };
                let size = user_data.format.size();
                if size.width == 0 || size.height == 0 {
                    return;
                }

                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let data = &mut datas[0];
                let chunk = data.chunk();
                let chunk_size = chunk.size() as usize;
                let chunk_offset = chunk.offset() as usize;
                let stride = chunk.stride().max(0) as usize;
                if chunk_size == 0 {
                    return;
                }

                let Some(raw) = data.data() else {
                    return;
                };
                let Some(end) = chunk_offset.checked_add(chunk_size) else {
                    return;
                };
                if end > raw.len() {
                    return;
                }

                let raw_frame_bytes = &raw[chunk_offset..end];
                if user_data.source_type == Some(SourceType::WINDOW) {
                    let size_changed = (size.width, size.height) != user_data.last_stream_size;
                    let refresh_due = user_data
                        .last_geom_refresh
                        .map(|t| t.elapsed() >= Duration::from_millis(250))
                        .unwrap_or(true);
                    if size_changed || refresh_due {
                        let monitors = query_hypr_monitors_info();
                        let clients = query_hypr_windows_info();
                        let resolved = resolve_window_geometry_for_stream(
                            size.width,
                            size.height,
                            user_data.portal_position,
                            user_data.portal_size,
                            &clients,
                            &monitors,
                            user_data.tracked_hypr_address.as_deref(),
                            |candidates| {
                                let uncropped = CropRect {
                                    x: 0,
                                    y: 0,
                                    width: size.width,
                                    height: size.height,
                                };
                                convert_and_crop_to_rgb24(
                                    raw_frame_bytes,
                                    size.width,
                                    size.height,
                                    stride,
                                    pixel_format,
                                    uncropped,
                                    None,
                                )
                                .ok()
                                .and_then(|stream_frame| {
                                    disambiguate_hypr_window_visually(
                                        candidates,
                                        &monitors,
                                        &stream_frame,
                                    )
                                })
                            },
                            get_monitor_for_point,
                        );
                        if let Some(resolved) = resolved {
                            user_data.tracked_hypr_address = resolved.tracked_hypr_address;
                            user_data.resolved_window = Some(resolved.window_rect);
                            if resolved.monitor_rect.is_some() {
                                user_data.resolved_mon = resolved.monitor_rect;
                                user_data.resolved_mon_name = resolved.monitor_name;
                            }
                            let mon = user_data.resolved_mon.unwrap_or(user_data.mon_rect);
                            if let Some(addr) = user_data.tracked_hypr_address.as_deref() {
                                let (rects, focused) = compute_hypr_occluding_rects(
                                    &clients,
                                    addr,
                                    (mon.0, mon.1),
                                    (mon.2, mon.3),
                                );
                                user_data.occluding_rects = rects;
                                user_data.target_window_focused = focused;
                            } else {
                                user_data.occluding_rects.clear();
                                user_data.target_window_focused = true;
                            }
                            user_data.warned_missing_window_geom = false;
                        } else {
                            user_data.tracked_hypr_address = None;
                            user_data.resolved_window = None;
                            user_data.occluding_rects.clear();
                            user_data.target_window_focused = true;
                            if !user_data.warned_missing_window_geom {
                                warn!(
                                    "Could not resolve window geometry for PipeWire stream {}x{}; using initial scan rect {:?}",
                                    size.width, size.height, user_data.scan_rect
                                );
                                user_data.warned_missing_window_geom = true;
                            }
                        }
                        user_data.last_geom_refresh = Some(Instant::now());
                        user_data.last_stream_size = (size.width, size.height);
                    }
                } else if user_data.source_type == Some(SourceType::VIRTUAL) {
                    let size_changed = (size.width, size.height) != user_data.last_stream_size;
                    let refresh_due = user_data
                        .last_geom_refresh
                        .map(|t| t.elapsed() >= Duration::from_millis(250))
                        .unwrap_or(true);
                    if size_changed || (user_data.resolved_window.is_none() && refresh_due) {
                        let monitors = query_monitor_snapshot_targets();
                        let resolved = resolve_virtual_geometry_for_stream(
                            size.width,
                            size.height,
                            user_data.portal_position,
                            user_data.portal_size,
                            &monitors,
                            |targets| {
                                let uncropped = CropRect {
                                    x: 0,
                                    y: 0,
                                    width: size.width,
                                    height: size.height,
                                };
                                convert_and_crop_to_rgb24(
                                    raw_frame_bytes,
                                    size.width,
                                    size.height,
                                    stride,
                                    pixel_format,
                                    uncropped,
                                    None,
                                )
                                .ok()
                                .and_then(|stream_frame| {
                                    locate_region_with_grim(targets, &stream_frame)
                                })
                            },
                            get_monitor_for_point,
                        );
                        if let Some(resolved) = resolved {
                            user_data.tracked_hypr_address = None;
                            user_data.resolved_window = Some(resolved.window_rect);
                            if resolved.monitor_rect.is_some() {
                                user_data.resolved_mon = resolved.monitor_rect;
                                user_data.resolved_mon_name = resolved.monitor_name;
                            }
                            user_data.warned_missing_window_geom = false;
                        } else {
                            user_data.tracked_hypr_address = None;
                            user_data.resolved_window = None;
                            if !user_data.warned_missing_window_geom {
                                warn!(
                                    "Could not resolve virtual region geometry for PipeWire stream {}x{}; using initial scan rect {:?}",
                                    size.width, size.height, user_data.scan_rect
                                );
                                user_data.warned_missing_window_geom = true;
                            }
                        }
                        user_data.last_geom_refresh = Some(Instant::now());
                        user_data.last_stream_size = (size.width, size.height);
                    }
                }

                let plan = resolve_portal_crop_and_geometry(
                    user_data.source_type,
                    size.width,
                    size.height,
                    user_data.scan_rect,
                    user_data.mon_rect,
                    user_data.resolved_window,
                    user_data.resolved_mon,
                );
                match convert_and_crop_to_rgb24(
                    raw_frame_bytes,
                    size.width,
                    size.height,
                    stride,
                    pixel_format,
                    plan.crop,
                    plan.target_size,
                ) {
                    Ok(frame) => {
                        let (lock, cvar) = &*user_data.shared;
                        let mut slot = lock.lock().unwrap();
                        slot.latest_frame = Some(frame);
                        slot.effective_scan = plan.effective_scan;
                        slot.effective_mon = plan.effective_mon;
                        slot.effective_mon_name = user_data.resolved_mon_name.clone();
                        slot.occluding_rects = user_data.occluding_rects.clone();
                        slot.target_window_focused = user_data.target_window_focused;
                        slot.frame_seq = slot.frame_seq.saturating_add(1);
                        slot.state = PortalStreamState::Running;
                        cvar.notify_all();
                    }
                    Err(e) => {
                        warn!("Skipping malformed PipeWire frame: {e}");
                    }
                }
            })
            .register()?;

        let obj = spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            spa::pod::property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA,
                VideoFormat::RGB,
                VideoFormat::BGR,
            ),
            spa::pod::property!(
                FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                Rectangle {
                    width: mon_rect.2.max(1),
                    height: mon_rect.3.max(1),
                },
                Rectangle {
                    width: 1,
                    height: 1,
                },
                Rectangle {
                    width: 8192,
                    height: 8192,
                }
            ),
            spa::pod::property!(
                FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                Fraction {
                    num: 120,
                    denom: 1
                },
                Fraction { num: 0, denom: 1 },
                Fraction {
                    num: 144,
                    denom: 1
                }
            ),
        );

        let serialized: Vec<u8> =
            PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
                .expect("serialize PipeWire format pod")
                .0
                .into_inner();
        let mut params = [Pod::from_bytes(&serialized).expect("valid SPA pod bytes")];

        stream.connect(
            Direction::Input,
            Some(node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )?;

        mainloop.run();
        Ok(())
    })();

    let (lock, cvar) = &*shared;
    let mut slot = lock.lock().unwrap();
    if let Err(e) = result {
        slot.state = PortalStreamState::Disconnected(format!("PipeWire error: {e}"));
    } else if !matches!(slot.state, PortalStreamState::Disconnected(_)) {
        slot.state = PortalStreamState::Stopped;
    }
    cvar.notify_all();
}

/// Overlay-excluding Wayland screen capture backed by `xdg-desktop-portal` ScreenCast and PipeWire.
pub struct PipeWirePortalCapture {
    captures_own_overlay: bool,
    shared: Arc<(Mutex<StreamSlot>, Condvar)>,
    quit_tx: Option<pw::channel::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    _session: Session<Screencast>,
}

fn wait_for_fresh_frame_shared(
    shared: &Arc<(Mutex<StreamSlot>, Condvar)>,
    timeout: Duration,
) -> Result<Frame> {
    let (lock, cvar) = &**shared;
    let deadline = Instant::now() + timeout;
    let mut slot = lock.lock().unwrap();
    let start_seq = slot.frame_seq;
    loop {
        if slot.frame_seq > start_seq {
            if let Some(ref frame) = slot.latest_frame {
                return Ok(frame.clone());
            }
        }
        if let PortalStreamState::Disconnected(ref msg) = slot.state {
            return Err(WaytransError::Capture(msg.clone()));
        }
        if matches!(slot.state, PortalStreamState::Stopped) {
            return Err(WaytransError::Capture(
                "PipeWire capture stream stopped".into(),
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if let Some(ref frame) = slot.latest_frame {
                return Ok(frame.clone());
            }
            return Err(WaytransError::Capture(
                "Timed out waiting for fresh PipeWire portal frame".into(),
            ));
        }
        let (guard, wait_res) = cvar.wait_timeout(slot, remaining).unwrap();
        slot = guard;
        if wait_res.timed_out() {
            if slot.frame_seq > start_seq {
                if let Some(ref frame) = slot.latest_frame {
                    return Ok(frame.clone());
                }
            }
            if let Some(ref frame) = slot.latest_frame {
                return Ok(frame.clone());
            }
            return Err(WaytransError::Capture(
                "Timed out waiting for fresh PipeWire portal frame".into(),
            ));
        }
    }
}

impl PipeWirePortalCapture {
    pub fn connect(
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Result<Self> {
        let token_path = default_restore_token_path();
        let negotiation = negotiate_portal_session(&token_path)?;
        let scan_rect = (scan_x, scan_y, scan_w, scan_h);
        let mon_rect = (mon_x, mon_y, mon_w, mon_h);
        let shared = Arc::new((Mutex::new(StreamSlot::new(scan_rect, mon_rect)), Condvar::new()));
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();

        let thread_shared = Arc::clone(&shared);
        let fd = negotiation.fd;
        let node_id = negotiation.node_id;
        let source_type = negotiation.source_type;
        let portal_position = negotiation.portal_position;
        let portal_size = negotiation.portal_size;
        let captures_own_overlay = portal_stream_captures_own_overlay(source_type);
        if captures_own_overlay {
            warn!(
                "Portal source {:?} includes the waytrans overlay and requires the hide-to-peek fallback. Select the specific game window in the portal picker, or exclude waytrans-hud-overlay from screencopy in compositor rules, for overlay-excluding capture.",
                source_type
            );
        }

        let worker = thread::Builder::new()
            .name("waytrans-pipewire".into())
            .spawn(move || {
                run_pipewire_loop(
                    fd,
                    node_id,
                    source_type,
                    portal_position,
                    portal_size,
                    scan_rect,
                    mon_rect,
                    quit_rx,
                    thread_shared,
                );
            })
            .map_err(|e| {
                WaytransError::Capture(format!("Failed to spawn PipeWire thread: {e}"))
            })?;

        let capture = Self {
            captures_own_overlay,
            shared,
            quit_tx: Some(quit_tx),
            worker: Some(worker),
            _session: negotiation.session,
        };

        capture.wait_for_frame(FIRST_FRAME_TIMEOUT)?;

        let (eff_scan, eff_mon, eff_mon_name) = {
            let slot = capture.shared.0.lock().unwrap();
            (
                slot.effective_scan,
                slot.effective_mon,
                slot.effective_mon_name.clone(),
            )
        };
        info!(
            "PipeWire portal capture connected (node={}, source_type={:?}, portal_pos={:?}, portal_size={:?}, scan={:?}, mon={:?}, output={:?}, captures_own_overlay={})",
            node_id, source_type, portal_position, portal_size, eff_scan, eff_mon, eff_mon_name, captures_own_overlay
        );
        Ok(capture)
    }

    pub fn monitor_name(&self) -> Option<String> {
        self.shared.0.lock().unwrap().effective_mon_name.clone()
    }

    fn wait_for_fresh_frame(&self, timeout: Duration) -> Result<Frame> {
        wait_for_fresh_frame_shared(&self.shared, timeout)
    }

    fn wait_for_frame(&self, timeout: Duration) -> Result<Frame> {
        let (lock, cvar) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut slot = lock.lock().unwrap();
        loop {
            if let PortalStreamState::Disconnected(ref msg) = slot.state {
                return Err(WaytransError::Capture(msg.clone()));
            }
            if matches!(slot.state, PortalStreamState::Stopped) {
                return Err(WaytransError::Capture(
                    "PipeWire capture stream stopped".into(),
                ));
            }
            if let Some(ref frame) = slot.latest_frame {
                return Ok(frame.clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WaytransError::Capture(
                    "Timed out waiting for PipeWire portal frame".into(),
                ));
            }
            let (guard, wait_res) = cvar.wait_timeout(slot, remaining).unwrap();
            slot = guard;
            if wait_res.timed_out() && slot.latest_frame.is_none() {
                return Err(WaytransError::Capture(
                    "Timed out waiting for PipeWire portal frame".into(),
                ));
            }
        }
    }
}

impl Drop for PipeWirePortalCapture {
    fn drop(&mut self) {
        if let Some(tx) = self.quit_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl ScreenCapture for PipeWirePortalCapture {
    fn capture(&mut self) -> Result<Frame> {
        self.wait_for_frame(CAPTURE_WAIT_TIMEOUT)
    }

    fn capture_fresh(&mut self, timeout: Duration) -> Result<Frame> {
        self.wait_for_fresh_frame(timeout)
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        self.shared.0.lock().unwrap().effective_scan
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        self.shared.0.lock().unwrap().effective_mon
    }

    fn captures_own_overlay(&self) -> bool {
        self.captures_own_overlay
    }

    fn occluding_rects(&self) -> Vec<Rect> {
        self.shared.0.lock().unwrap().occluding_rects.clone()
    }

    fn target_window_focused(&self) -> bool {
        self.shared.0.lock().unwrap().target_window_focused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgrx_with_padded_stride_and_crop() {
        // 3x2 BGRx frame with stride 16 (4 bytes padding per row)
        let mut buf = vec![0u8; 32];
        // Row 0: (10,20,30), (40,50,60), (70,80,90) in RGB -> stored as B,G,R,X
        buf[0..4].copy_from_slice(&[30, 20, 10, 255]);
        buf[4..8].copy_from_slice(&[60, 50, 40, 255]);
        buf[8..12].copy_from_slice(&[90, 80, 70, 255]);
        // Row 1 at offset 16: (1,2,3), (4,5,6), (7,8,9) in RGB
        buf[16..20].copy_from_slice(&[3, 2, 1, 255]);
        buf[20..24].copy_from_slice(&[6, 5, 4, 255]);
        buf[24..28].copy_from_slice(&[9, 8, 7, 255]);

        let crop = CropRect {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        };
        let frame =
            convert_and_crop_to_rgb24(&buf, 3, 2, 16, PixelFormat::Bgrx, crop, None).unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 2);
        assert_eq!(frame.rgb, vec![40, 50, 60, 70, 80, 90, 4, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn converts_all_supported_pixel_formats_to_rgb24() {
        let cases: &[(PixelFormat, &[u8])] = &[
            (PixelFormat::Bgrx, &[30, 20, 10, 0]),
            (PixelFormat::Bgra, &[30, 20, 10, 255]),
            (PixelFormat::Rgbx, &[10, 20, 30, 0]),
            (PixelFormat::Rgba, &[10, 20, 30, 255]),
            (PixelFormat::Rgb, &[10, 20, 30]),
            (PixelFormat::Bgr, &[30, 20, 10]),
        ];
        let crop = CropRect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        for &(fmt, raw) in cases {
            let frame =
                convert_and_crop_to_rgb24(raw, 1, 1, fmt.bytes_per_pixel(), fmt, crop, None)
                    .unwrap();
            assert_eq!(frame.rgb, vec![10, 20, 30], "format {fmt:?}");
        }
    }

    #[test]
    fn scales_hidpi_stream_down_to_logical_target_size() {
        // 4x2 RGB stream where left half is red and right half is blue
        let mut raw = Vec::new();
        for _row in 0..2 {
            raw.extend_from_slice(&[255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255]);
        }
        let crop = CropRect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        let frame =
            convert_and_crop_to_rgb24(&raw, 4, 2, 12, PixelFormat::Rgb, crop, Some((2, 1)))
                .unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgb, vec![255, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn rejects_truncated_buffer_or_out_of_bounds_crop() {
        let crop = CropRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let err = convert_and_crop_to_rgb24(&[0u8; 8], 2, 2, 8, PixelFormat::Bgrx, crop, None)
            .unwrap_err();
        assert!(matches!(err, WaytransError::Capture(_)));

        let bad_crop = CropRect {
            x: 2,
            y: 0,
            width: 2,
            height: 2,
        };
        let err =
            convert_and_crop_to_rgb24(&[0u8; 16], 2, 2, 8, PixelFormat::Bgrx, bad_crop, None)
                .unwrap_err();
        assert!(matches!(err, WaytransError::Capture(_)));
    }

    #[test]
    fn computes_proportional_crop_for_fullscreen_bottom_and_hidpi() {
        // Fullscreen 1:1
        assert_eq!(
            compute_proportional_crop(1920, 1080, (0, 0, 1920, 1080), (0, 0, 1920, 1080)),
            CropRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );

        // Bottom 35% zone on 2x HiDPI stream (3840x2160 stream for 1920x1080 logical monitor)
        assert_eq!(
            compute_proportional_crop(3840, 2160, (0, 702, 1920, 378), (0, 0, 1920, 1080)),
            CropRect {
                x: 0,
                y: 1404,
                width: 3840,
                height: 756
            }
        );

        // Offset monitor (second monitor starting at x=2560)
        assert_eq!(
            compute_proportional_crop(1920, 1080, (2560, 540, 1920, 540), (2560, 0, 1920, 1080)),
            CropRect {
                x: 0,
                y: 540,
                width: 1920,
                height: 540
            }
        );
    }

    #[test]
    fn detects_whether_portal_stream_captures_own_overlay() {
        assert!(!portal_stream_captures_own_overlay(Some(SourceType::WINDOW)));
        assert!(portal_stream_captures_own_overlay(Some(SourceType::MONITOR)));
        assert!(portal_stream_captures_own_overlay(Some(SourceType::VIRTUAL)));
        assert!(portal_stream_captures_own_overlay(None));
    }

    #[test]
    fn computes_window_and_monitor_source_crop_scale() {
        let mon = (0, 0, 1920u32, 1080u32);

        let (crop, target) = compute_source_crop(
            Some(SourceType::MONITOR),
            3840,
            2160,
            (0, 0, 1920, 1080),
            mon,
        );
        assert_eq!(crop, CropRect { x: 0, y: 0, width: 3840, height: 2160 });
        assert_eq!(target, Some((1920, 1080)));

        let (crop, target) = compute_source_crop(
            Some(SourceType::WINDOW),
            1920,
            1080,
            (0, 0, 1920, 1080),
            mon,
        );
        assert_eq!(crop, CropRect { x: 0, y: 0, width: 1920, height: 1080 });
        assert_eq!(target, Some((1920, 1080)));

        let (crop, target) = compute_source_crop(
            Some(SourceType::WINDOW),
            960,
            540,
            (0, 0, 1920, 1080),
            mon,
        );
        assert_eq!(crop, CropRect { x: 0, y: 0, width: 960, height: 540 });
        assert_eq!(target, None);
    }

    #[test]
    fn wait_for_fresh_frame_blocks_until_frame_seq_advances() {
        let shared = Arc::new((
            Mutex::new(StreamSlot::new((0, 0, 1, 1), (0, 0, 1, 1))),
            Condvar::new(),
        ));
        {
            let (lock, _) = &*shared;
            let mut slot = lock.lock().unwrap();
            slot.state = PortalStreamState::Running;
            slot.latest_frame = Some(Frame::new(1, 1, vec![10, 20, 30]));
            slot.frame_seq = 1;
        }
        let producer = Arc::clone(&shared);
        let started = Instant::now();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let (lock, cvar) = &*producer;
            let mut slot = lock.lock().unwrap();
            slot.latest_frame = Some(Frame::new(1, 1, vec![40, 50, 60]));
            slot.frame_seq += 1;
            cvar.notify_all();
        });

        let frame = wait_for_fresh_frame_shared(&shared, Duration::from_millis(500)).unwrap();
        let elapsed = started.elapsed();
        handle.join().unwrap();
        assert!(elapsed >= Duration::from_millis(20));
        assert_eq!(frame.rgb, vec![40, 50, 60]);
    }

    #[test]
    fn wait_for_fresh_frame_falls_back_to_latest_frame_on_timeout() {
        let shared = Arc::new((
            Mutex::new(StreamSlot::new((0, 0, 1, 1), (0, 0, 1, 1))),
            Condvar::new(),
        ));
        {
            let (lock, _) = &*shared;
            let mut slot = lock.lock().unwrap();
            slot.state = PortalStreamState::Running;
            slot.latest_frame = Some(Frame::new(1, 1, vec![1, 2, 3]));
            slot.frame_seq = 3;
        }
        let started = Instant::now();
        let frame = wait_for_fresh_frame_shared(&shared, Duration::from_millis(25)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(20));
        assert_eq!(frame.rgb, vec![1, 2, 3]);
    }

    #[test]
    fn roundtrips_restore_token_and_handles_missing_file() {
        let dir = std::env::temp_dir().join(format!("waytrans-portal-test-{}", std::process::id()));
        let token_path = dir.join("nested").join("portal_restore_token");
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(load_restore_token_from(&token_path), None);
        save_restore_token_to(&token_path, "token-abc-123\n").unwrap();
        assert_eq!(
            load_restore_token_from(&token_path).as_deref(),
            Some("token-abc-123")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_hidpi_window_crop_and_small_window_unscaled_crop() {
        let mon = (0, 0, 1920u32, 1080u32);
        let (crop, target) = compute_source_crop(
            Some(SourceType::WINDOW),
            3840,
            2160,
            (0, 0, 1920, 1080),
            mon,
        );
        assert_eq!(
            crop,
            CropRect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160
            }
        );
        assert_eq!(target, Some((1920, 1080)));

        let (crop_small, target_small) = compute_source_crop(
            Some(SourceType::WINDOW),
            1280,
            720,
            (0, 0, 1920, 1080),
            mon,
        );
        assert_eq!(
            crop_small,
            CropRect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720
            }
        );
        assert_eq!(target_small, None);
    }

    #[test]
    fn revoked_restore_token_is_cleared_and_retried_tokenless() {
        let dir = std::env::temp_dir().join(format!(
            "waytrans-portal-retry-test-{}",
            std::process::id()
        ));
        let token_path = dir.join("portal_restore_token");
        let _ = fs::remove_dir_all(&dir);
        save_restore_token_to(&token_path, "revoked-token").unwrap();

        let mut seen_tokens: Vec<Option<String>> = Vec::new();
        let result = negotiate_with_token_retry(&token_path, |tok| {
            seen_tokens.push(tok.map(str::to_string));
            if tok.is_some() {
                Err(WaytransError::Capture("SelectSources failed".into()))
            } else {
                Ok("fresh-session")
            }
        })
        .unwrap();

        assert_eq!(result, "fresh-session");
        assert_eq!(
            seen_tokens,
            vec![Some("revoked-token".to_string()), None]
        );
        assert_eq!(load_restore_token_from(&token_path), None);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_non_fullscreen_window_geometry_for_persona4_case() {
        let mon = (0, 0, 1920u32, 1080u32);
        let win = (282, 142, 1356u32, 836u32);
        let plan = resolve_portal_crop_and_geometry(
            Some(SourceType::WINDOW),
            1356,
            836,
            mon,
            mon,
            Some(win),
            Some(mon),
        );
        assert_eq!(
            plan.crop,
            CropRect {
                x: 0,
                y: 0,
                width: 1356,
                height: 836
            }
        );
        assert_eq!(plan.target_size, Some((1356, 836)));
        assert_eq!(plan.effective_scan, win);
        assert_eq!(plan.effective_mon, mon);
    }

    #[test]
    fn resolves_hidpi_half_screen_window_without_stretching() {
        let mon = (0, 0, 1920u32, 1080u32);
        let win = (960, 0, 960u32, 1080u32);
        let plan = resolve_portal_crop_and_geometry(
            Some(SourceType::WINDOW),
            1920,
            2160,
            mon,
            mon,
            Some(win),
            Some(mon),
        );
        assert_eq!(
            plan.crop,
            CropRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 2160
            }
        );
        assert_eq!(plan.target_size, Some((960, 1080)));
        assert_eq!(plan.effective_scan, win);
        assert_eq!(plan.effective_mon, mon);
    }

    #[test]
    fn resolves_multi_monitor_region_and_offscreen_window_geometry() {
        let primary_mon = (0, 0, 1920u32, 1080u32);
        let secondary_mon = (1920, 0, 1920u32, 1080u32);
        let win_on_secondary = (1934, 54, 1892u32, 1012u32);
        let multi = resolve_portal_crop_and_geometry(
            Some(SourceType::WINDOW),
            1892,
            1012,
            primary_mon,
            primary_mon,
            Some(win_on_secondary),
            Some(secondary_mon),
        );
        assert_eq!(multi.effective_mon, secondary_mon);
        assert_eq!(multi.effective_scan, win_on_secondary);
        assert_eq!(multi.target_size, Some((1892, 1012)));

        let region = (382, 642, 600u32, 200u32);
        let p4_win = (282, 142, 1356u32, 836u32);
        let cropped = resolve_portal_crop_and_geometry(
            Some(SourceType::WINDOW),
            1356,
            836,
            region,
            primary_mon,
            Some(p4_win),
            Some(primary_mon),
        );
        assert_eq!(
            cropped.crop,
            CropRect {
                x: 100,
                y: 500,
                width: 600,
                height: 200
            }
        );
        assert_eq!(cropped.effective_scan, region);
        assert_eq!(cropped.target_size, Some((600, 200)));

        let offscreen_win = (-20, 100, 1000u32, 600u32);
        let clipped = resolve_portal_crop_and_geometry(
            Some(SourceType::WINDOW),
            1000,
            600,
            primary_mon,
            primary_mon,
            Some(offscreen_win),
            Some(primary_mon),
        );
        assert_eq!(clipped.effective_scan, (0, 100, 980, 600));
        assert_eq!(
            clipped.crop,
            CropRect {
                x: 20,
                y: 0,
                width: 980,
                height: 600
            }
        );
        assert_eq!(clipped.target_size, Some((980, 600)));
    }

    #[test]
    fn hyprland_window_geometry_overrides_dummy_zero_portal_position() {
        let monitors = vec![HyprMonitorInfo {
            id: 0,
            name: Some("DP-2".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
            active_workspace_id: Some(4),
        }];
        let clients = vec![HyprWindowInfo {
            address: "0x5576dbab7840".into(),
            x: 282,
            y: 142,
            width: 1356,
            height: 836,
            monitor_id: 0,
            workspace_id: Some(4),
            mapped: true,
            hidden: false,
            floating: false,
            pinned: false,
            focus_history_id: 3,
            fullscreen: 0,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        }];

        let resolved = resolve_window_geometry_for_stream(
            1356,
            836,
            Some((0, 0)),
            Some((1356, 836)),
            &clients,
            &monitors,
            None,
            |_| None,
            |_, _| None,
        )
        .expect("should resolve Hyprland window geometry despite portal_position=(0,0)");
        assert_eq!(resolved.window_rect, (282, 142, 1356, 836));
        assert_eq!(resolved.monitor_rect, Some((0, 0, 1920, 1080)));
        assert_eq!(resolved.monitor_name.as_deref(), Some("DP-2"));
        assert_eq!(
            resolved.tracked_hypr_address.as_deref(),
            Some("0x5576dbab7840")
        );

        let moved_clients = vec![HyprWindowInfo {
            x: 400,
            y: 200,
            ..clients[0].clone()
        }];
        let moved = resolve_window_geometry_for_stream(
            1356,
            836,
            Some((0, 0)),
            Some((1356, 836)),
            &moved_clients,
            &monitors,
            resolved.tracked_hypr_address.as_deref(),
            |_| None,
            |_, _| None,
        )
        .expect("should track moved window despite static portal_position=(0,0)");
        assert_eq!(moved.window_rect, (400, 200, 1356, 836));
    }

    #[test]
    fn non_hyprland_compositor_falls_back_to_portal_position() {
        let resolved = resolve_window_geometry_for_stream(
            1280,
            720,
            Some((120, 80)),
            Some((1280, 720)),
            &[],
            &[],
            None,
            |_| None,
            |x, y| {
                assert_eq!((x, y), (760, 440));
                Some(OutputGeometry {
                    name: Some("DP-1".into()),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                })
            },
        )
        .expect("should fall back to portal position when no Hyprland clients exist");
        assert_eq!(resolved.window_rect, (120, 80, 1280, 720));
        assert_eq!(resolved.monitor_rect, Some((0, 0, 1920, 1080)));
        assert_eq!(resolved.monitor_name.as_deref(), Some("DP-1"));
        assert_eq!(resolved.tracked_hypr_address, None);
    }

    #[test]
    fn hyprland_unmatched_stream_ignores_dummy_zero_portal_position() {
        let monitors = vec![HyprMonitorInfo {
            id: 0,
            name: Some("DP-2".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
            active_workspace_id: Some(4),
        }];
        let clients = vec![HyprWindowInfo {
            address: "0x1".into(),
            x: 32,
            y: 72,
            width: 532,
            height: 976,
            monitor_id: 0,
            workspace_id: Some(4),
            mapped: true,
            hidden: false,
            floating: false,
            pinned: false,
            focus_history_id: 0,
            fullscreen: 0,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        }];

        let resolved = resolve_window_geometry_for_stream(
            1356,
            836,
            Some((0, 0)),
            Some((1356, 836)),
            &clients,
            &monitors,
            None,
            |_| None,
            |_, _| None,
        );
        assert_eq!(resolved, None);
    }

    #[test]
    fn resolve_virtual_geometry_uses_visual_localization_for_zero_portal_position() {
        let monitors = vec![MonitorSnapshotTarget {
            name: Some("DP-2".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
        }];
        let mut called = false;
        let resolved = resolve_virtual_geometry_for_stream(
            1317,
            489,
            Some((0, 0)),
            Some((1317, 489)),
            &monitors,
            |_| {
                called = true;
                Some((
                    (288, 457, 1317, 489),
                    (0, 0, 1920, 1080),
                    Some("DP-2".into()),
                ))
            },
            |_, _| None,
        )
        .expect("should resolve virtual geometry via visual localization");
        assert!(called);
        assert_eq!(resolved.window_rect, (288, 457, 1317, 489));
        assert_eq!(resolved.monitor_rect, Some((0, 0, 1920, 1080)));
        assert_eq!(resolved.monitor_name.as_deref(), Some("DP-2"));
        assert_eq!(resolved.tracked_hypr_address, None);
    }

    #[test]
    fn resolve_virtual_geometry_uses_nonzero_portal_position_without_visual_lookup() {
        let monitors = vec![MonitorSnapshotTarget {
            name: Some("DP-2".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
        }];
        let mut visual_called = false;
        let resolved = resolve_virtual_geometry_for_stream(
            800,
            400,
            Some((200, 300)),
            Some((800, 400)),
            &monitors,
            |_| {
                visual_called = true;
                None
            },
            |x, y| {
                assert_eq!((x, y), (600, 500));
                Some(OutputGeometry {
                    name: Some("DP-2".into()),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                })
            },
        )
        .expect("should use non-zero portal position");
        assert!(!visual_called);
        assert_eq!(resolved.window_rect, (200, 300, 800, 400));
        assert_eq!(resolved.monitor_rect, Some((0, 0, 1920, 1080)));
        assert_eq!(resolved.monitor_name.as_deref(), Some("DP-2"));
        assert_eq!(resolved.tracked_hypr_address, None);
    }

    #[test]
    fn resolves_virtual_region_geometry_on_primary_monitor() {
        let mon = (0, 0, 1920u32, 1080u32);
        let region = (288, 457, 1317u32, 489u32);
        let plan = resolve_portal_crop_and_geometry(
            Some(SourceType::VIRTUAL),
            1317,
            489,
            mon,
            mon,
            Some(region),
            Some(mon),
        );
        assert_eq!(plan.effective_scan, (288, 457, 1317, 489));
        assert_eq!(plan.target_size, Some((1317, 489)));
        assert_eq!(
            plan.crop,
            CropRect {
                x: 0,
                y: 0,
                width: 1317,
                height: 489
            }
        );
        assert_eq!(plan.effective_mon, mon);
    }

    #[test]
    fn resolves_virtual_region_geometry_on_secondary_monitor() {
        let primary_mon = (0, 0, 1920u32, 1080u32);
        let secondary_mon = (1920, 0, 1920u32, 1080u32);
        let region = (2120, 300, 800u32, 400u32);
        let plan = resolve_portal_crop_and_geometry(
            Some(SourceType::VIRTUAL),
            800,
            400,
            primary_mon,
            primary_mon,
            Some(region),
            Some(secondary_mon),
        );
        assert_eq!(plan.effective_scan, (2120, 300, 800, 400));
        assert_eq!(plan.target_size, Some((800, 400)));
        assert_eq!(
            plan.crop,
            CropRect {
                x: 0,
                y: 0,
                width: 800,
                height: 400
            }
        );
        assert_eq!(plan.effective_mon, secondary_mon);
    }
}
