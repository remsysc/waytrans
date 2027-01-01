use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::{delegate_output, delegate_registry, registry_handlers};
use tracing::warn;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_output;
use wayland_client::{Connection, QueueHandle};
use waytrans_core::{
    CaptureEvent, CaptureTrust, Frame, Rect, RegionSpec, Result, ScreenCapture, WaytransError,
};

use crate::ext_copy::ExtToplevelCapture;
use crate::portal::PipeWirePortalCapture;

#[derive(Deserialize)]
struct HyprWorkspaceRef {
    id: Option<i32>,
}

#[derive(Deserialize)]
struct HyprMonitor {
    id: Option<i32>,
    name: Option<String>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: Option<f64>,
    transform: Option<i32>,
    focused: Option<bool>,
    #[serde(rename = "activeWorkspace")]
    active_workspace: Option<HyprWorkspaceRef>,
}

#[derive(Deserialize)]
struct HyprClientRaw {
    address: String,
    at: [i32; 2],
    size: [i32; 2],
    monitor: i32,
    #[serde(default)]
    workspace: Option<HyprWorkspaceRef>,
    mapped: bool,
    hidden: bool,
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    pinned: bool,
    #[serde(rename = "focusHistoryID")]
    focus_history_id: Option<i32>,
    fullscreen: Option<i32>,
    #[serde(rename = "stableId", default)]
    stable_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    class: Option<String>,
    #[serde(rename = "initialTitle", default)]
    initial_title: Option<String>,
    #[serde(rename = "initialClass", default)]
    initial_class: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HyprMonitorInfo {
    pub id: i32,
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale: f64,
    pub focused: bool,
    pub active_workspace_id: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyprWindowInfo {
    pub address: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub monitor_id: i32,
    pub workspace_id: Option<i32>,
    pub mapped: bool,
    pub hidden: bool,
    pub floating: bool,
    pub pinned: bool,
    pub focus_history_id: i32,
    pub fullscreen: i32,
    pub stable_id: Option<String>,
    pub title: String,
    pub class: String,
    pub initial_title: String,
    pub initial_class: String,
}

#[derive(Deserialize)]
struct HyprActiveWindow {
    title: Option<String>,
    class: Option<String>,
    #[serde(rename = "initialTitle")]
    initial_title: Option<String>,
    #[serde(rename = "initialClass")]
    initial_class: Option<String>,
}

fn hypr_window_identity(win: HyprActiveWindow) -> Option<(String, String)> {
    let title = match (win.title.unwrap_or_default(), win.initial_title.unwrap_or_default()) {
        (t, it) if !t.is_empty() && !it.is_empty() && t != it => format!("{t} | {it}"),
        (t, _it) if !t.is_empty() => t,
        (_, it) => it,
    };
    let class = match (win.class.unwrap_or_default(), win.initial_class.unwrap_or_default()) {
        (c, ic) if !c.is_empty() && !ic.is_empty() && c != ic => format!("{c} | {ic}"),
        (c, _ic) if !c.is_empty() => c,
        (_, ic) => ic,
    };
    if title.is_empty() && class.is_empty() {
        None
    } else {
        Some((title, class))
    }
}

pub fn get_active_window_identity() -> Option<(String, String)> {
    let bytes = crate::placement::hypr_query_activewindow_bytes()?;
    let win: HyprActiveWindow = serde_json::from_slice(&bytes).ok()?;
    hypr_window_identity(win)
}

/// Return open window `(title, class)` pairs with the focused window first,
/// followed by other open Hyprland clients so game profile auto-detection still
/// works when waytrans is started from a terminal or another workspace.
pub fn get_open_window_identities() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(active) = get_active_window_identity() {
        out.push(active);
    }
    let Some(bytes) = crate::placement::hypr_query_clients_bytes() else {
        return out;
    };
    let Ok(clients) = serde_json::from_slice::<Vec<HyprActiveWindow>>(&bytes) else {
        return out;
    };
    for win in clients {
        let Some(pair) = hypr_window_identity(win) else {
            continue;
        };
        if !out.contains(&pair) {
            out.push(pair);
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputGeometry {
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

struct OutputQueryApp {
    registry_state: RegistryState,
    output_state: OutputState,
}

impl OutputHandler for OutputQueryApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl ProvidesRegistryState for OutputQueryApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    registry_handlers![OutputState];
}

delegate_output!(OutputQueryApp);
delegate_registry!(OutputQueryApp);

pub fn select_output_geometry(
    outputs: &[OutputGeometry],
    focused_name: Option<&str>,
) -> Option<(i32, i32, u32, u32)> {
    let valid: Vec<&OutputGeometry> = outputs
        .iter()
        .filter(|o| o.width > 0 && o.height > 0)
        .collect();
    if valid.is_empty() {
        return None;
    }
    let chosen = focused_name
        .and_then(|target| {
            valid
                .iter()
                .copied()
                .find(|o| o.name.as_deref() == Some(target))
        })
        .unwrap_or(valid[0]);
    Some((chosen.x, chosen.y, chosen.width, chosen.height))
}

fn query_wayland_outputs() -> Vec<OutputGeometry> {
    let Ok(conn) = Connection::connect_to_env() else {
        return Vec::new();
    };
    let Ok((globals, mut event_queue)) = registry_queue_init::<OutputQueryApp>(&conn) else {
        return Vec::new();
    };
    let qh = event_queue.handle();
    let mut app = OutputQueryApp {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
    };
    let _ = event_queue.roundtrip(&mut app);
    let _ = event_queue.roundtrip(&mut app);

    let mut out = Vec::new();
    for wl_out in app.output_state.outputs() {
        let Some(info) = app.output_state.info(&wl_out) else {
            continue;
        };
        let (x, y) = info.logical_position.unwrap_or(info.location);
        let (width, height) = if let Some((lw, lh)) = info.logical_size {
            if lw > 0 && lh > 0 {
                (lw as u32, lh as u32)
            } else {
                (0, 0)
            }
        } else if let Some(mode) = info
            .modes
            .iter()
            .find(|m| m.current)
            .or_else(|| info.modes.first())
        {
            let scale = info.scale_factor.max(1);
            let (mut rw, mut rh) = mode.dimensions;
            if matches!(
                info.transform,
                wl_output::Transform::_90
                    | wl_output::Transform::_270
                    | wl_output::Transform::Flipped90
                    | wl_output::Transform::Flipped270
            ) {
                std::mem::swap(&mut rw, &mut rh);
            }
            ((rw / scale).max(1) as u32, (rh / scale).max(1) as u32)
        } else {
            (0, 0)
        };
        if width > 0 && height > 0 {
            out.push(OutputGeometry {
                name: info.name,
                x,
                y,
                width,
                height,
            });
        }
    }
    out
}

fn hyprland_monitors() -> Vec<HyprMonitor> {
    let Some(bytes) = crate::placement::hypr_query_monitors_bytes() else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<HyprMonitor>>(&bytes).unwrap_or_default()
}

fn hypr_monitor_logical_size(m: &HyprMonitor) -> (u32, u32, f64) {
    let scale = m.scale.filter(|&s| s > 0.0).unwrap_or(1.0);
    let mut raw_w = m.width;
    let mut raw_h = m.height;
    if matches!(m.transform.unwrap_or(0), 1 | 3 | 5 | 7) {
        std::mem::swap(&mut raw_w, &mut raw_h);
    }
    let lw = ((raw_w as f64 / scale).round() as i32).max(1) as u32;
    let lh = ((raw_h as f64 / scale).round() as i32).max(1) as u32;
    (lw, lh, scale)
}

pub fn query_hypr_monitors_info() -> Vec<HyprMonitorInfo> {
    hyprland_monitors()
        .into_iter()
        .enumerate()
        .map(|(idx, m)| {
            let (logical_width, logical_height, scale) = hypr_monitor_logical_size(&m);
            HyprMonitorInfo {
                id: m.id.unwrap_or(idx as i32),
                name: m.name,
                x: m.x,
                y: m.y,
                logical_width,
                logical_height,
                scale,
                focused: m.focused == Some(true),
                active_workspace_id: m.active_workspace.and_then(|ws| ws.id),
            }
        })
        .collect()
}

pub(crate) fn try_parse_hypr_windows_json(bytes: &[u8]) -> Option<Vec<HyprWindowInfo>> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if !value.is_array() {
        return None;
    }
    let clients: Vec<HyprClientRaw> = serde_json::from_slice(bytes).ok()?;
    Some(
        clients
            .into_iter()
            .map(|c| HyprWindowInfo {
                address: c.address,
                x: c.at[0],
                y: c.at[1],
                width: c.size[0].max(0) as u32,
                height: c.size[1].max(0) as u32,
                monitor_id: c.monitor,
                workspace_id: c.workspace.and_then(|ws| ws.id),
                mapped: c.mapped,
                hidden: c.hidden,
                floating: c.floating,
                pinned: c.pinned,
                focus_history_id: c.focus_history_id.unwrap_or(i32::MAX),
                fullscreen: c.fullscreen.unwrap_or(0),
                stable_id: c.stable_id.filter(|s| !s.is_empty()),
                title: c.title.unwrap_or_default(),
                class: c.class.unwrap_or_default(),
                initial_title: c.initial_title.unwrap_or_default(),
                initial_class: c.initial_class.unwrap_or_default(),
            })
            .collect(),
    )
}

pub(crate) fn parse_hypr_windows_json(bytes: &[u8]) -> Vec<HyprWindowInfo> {
    match try_parse_hypr_windows_json(bytes) {
        Some(windows) => windows,
        None => {
            warn!("Failed to parse hyprctl clients JSON");
            Vec::new()
        }
    }
}

pub fn compute_hypr_occluding_rects(
    clients: &[HyprWindowInfo],
    target_address: &str,
    monitor_origin: (i32, i32),
    monitor_size: (u32, u32),
) -> (Vec<Rect>, bool) {
    let Some(target) = clients.iter().find(|c| c.address == target_address) else {
        return (Vec::new(), true);
    };
    let target_focused = target.focus_history_id == 0;
    let tx0 = target.x;
    let ty0 = target.y;
    let tx1 = target.x.saturating_add(target.width as i32);
    let ty1 = target.y.saturating_add(target.height as i32);
    let mon_w = monitor_size.0 as i32;
    let mon_h = monitor_size.1 as i32;
    let mut out = Vec::new();
    for c in clients {
        if c.address == target.address || !c.mapped || c.hidden || c.width == 0 || c.height == 0 {
            continue;
        }
        if !c.pinned {
            let same_workspace = match (c.workspace_id, target.workspace_id) {
                (Some(client_ws), Some(target_ws)) => client_ws == target_ws,
                _ => false,
            };
            if !same_workspace {
                continue;
            }
        }
        let stacked_above = if c.fullscreen > 0 && target.fullscreen == 0 {
            true
        } else if target.fullscreen > 0
            && c.floating
            && !c.pinned
            && c.focus_history_id > target.focus_history_id
        {
            false
        } else if c.floating != target.floating {
            c.floating
        } else {
            c.focus_history_id < target.focus_history_id
        };
        if !stacked_above {
            continue;
        }
        let ix0 = tx0.max(c.x);
        let iy0 = ty0.max(c.y);
        let ix1 = tx1.min(c.x.saturating_add(c.width as i32));
        let iy1 = ty1.min(c.y.saturating_add(c.height as i32));
        if ix1 <= ix0 || iy1 <= iy0 {
            continue;
        }
        let lx0 = (ix0 - monitor_origin.0).clamp(0, mon_w);
        let ly0 = (iy0 - monitor_origin.1).clamp(0, mon_h);
        let lx1 = (ix1 - monitor_origin.0).clamp(0, mon_w);
        let ly1 = (iy1 - monitor_origin.1).clamp(0, mon_h);
        if lx1 > lx0 && ly1 > ly0 {
            out.push(Rect {
                left: lx0,
                top: ly0,
                right: lx1,
                bottom: ly1,
            });
        }
    }
    (out, target_focused)
}

pub fn query_hypr_windows_info() -> Vec<HyprWindowInfo> {
    let Some(bytes) = crate::placement::hypr_query_clients_bytes() else {
        return Vec::new();
    };
    parse_hypr_windows_json(&bytes)
}

pub fn select_output_for_point(
    outputs: &[OutputGeometry],
    x: i32,
    y: i32,
) -> Option<OutputGeometry> {
    outputs
        .iter()
        .find(|o| {
            o.width > 0
                && o.height > 0
                && x >= o.x
                && x < o.x.saturating_add(o.width as i32)
                && y >= o.y
                && y < o.y.saturating_add(o.height as i32)
        })
        .cloned()
}

pub fn get_monitor_for_point(x: i32, y: i32) -> Option<OutputGeometry> {
    let wayland_outputs = query_wayland_outputs();
    if let Some(out) = select_output_for_point(&wayland_outputs, x, y) {
        return Some(out);
    }
    let hypr_outputs: Vec<OutputGeometry> = query_hypr_monitors_info()
        .into_iter()
        .map(|m| OutputGeometry {
            name: m.name,
            x: m.x,
            y: m.y,
            width: m.logical_width,
            height: m.logical_height,
        })
        .collect();
    select_output_for_point(&hypr_outputs, x, y)
}

pub fn match_hypr_window_for_stream(
    clients: &[HyprWindowInfo],
    monitors: &[HyprMonitorInfo],
    stream_w: u32,
    stream_h: u32,
    preferred_address: Option<&str>,
) -> Vec<HyprWindowInfo> {
    let mut matched: Vec<(u32, bool, i32, HyprWindowInfo)> = Vec::new();
    for client in clients {
        if !client.mapped || client.hidden || client.width == 0 || client.height == 0 {
            continue;
        }
        let monitor = monitors.iter().find(|m| m.id == client.monitor_id);
        let scale = monitor.map(|m| m.scale).filter(|&s| s > 0.0).unwrap_or(1.0);
        let logical_dx = client.width.abs_diff(stream_w);
        let logical_dy = client.height.abs_diff(stream_h);
        let scaled_w = (client.width as f64 * scale).round().max(1.0) as u32;
        let scaled_h = (client.height as f64 * scale).round().max(1.0) as u32;
        let scaled_dx = scaled_w.abs_diff(stream_w);
        let scaled_dy = scaled_h.abs_diff(stream_h);

        let logical_ok = logical_dx <= 2 && logical_dy <= 2;
        let scaled_ok = scaled_dx <= 2 && scaled_dy <= 2;
        if !logical_ok && !scaled_ok {
            continue;
        }
        let err = match (logical_ok, scaled_ok) {
            (true, true) => (logical_dx + logical_dy).min(scaled_dx + scaled_dy),
            (true, false) => logical_dx + logical_dy,
            (false, true) => scaled_dx + scaled_dy,
            (false, false) => continue,
        };
        let on_active_workspace = monitor
            .and_then(|m| m.active_workspace_id)
            .zip(client.workspace_id)
            .map(|(m_ws, c_ws)| m_ws == c_ws)
            .unwrap_or(false);
        matched.push((err, !on_active_workspace, client.focus_history_id, client.clone()));
    }

    if let Some(min_err) = matched.iter().map(|entry| entry.0).min() {
        matched.retain(|entry| entry.0 == min_err);
        if let Some(addr) = preferred_address {
            if let Some(win) = matched.iter().find(|entry| entry.3.address == addr) {
                return vec![win.3.clone()];
            }
        }
        matched.sort_by_key(|entry| (entry.1, entry.2));
        return matched.into_iter().map(|entry| entry.3).collect();
    }

    if let Some(addr) = preferred_address {
        if let Some(win) = clients
            .iter()
            .find(|c| c.address == addr && c.mapped && !c.hidden && c.width > 0 && c.height > 0)
        {
            return vec![win.clone()];
        }
    }

    Vec::new()
}

pub fn check_slurp_dependency() -> Result<()> {
    if !which_exists("slurp") {
        return Err(WaytransError::Capture(
            "Missing required Wayland capture tool: slurp. Install it via your package manager."
                .into(),
        ));
    }
    Ok(())
}

pub fn check_capture_dependencies(need_slurp: bool) -> Result<()> {
    let mut missing = Vec::new();
    if !which_exists("grim") {
        missing.push("grim");
    }
    if need_slurp && !which_exists("slurp") {
        missing.push("slurp");
    }
    if !missing.is_empty() {
        return Err(WaytransError::Capture(format!(
            "Missing required Wayland capture tools: {}. Install them via your package manager.",
            missing.join(", ")
        )));
    }
    Ok(())
}

pub fn which_exists(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file())
        })
        .unwrap_or(false)
}

pub fn get_active_monitor_geometry() -> (i32, i32, u32, u32) {
    let monitors = hyprland_monitors();
    let focused_name = monitors
        .iter()
        .find(|m| m.focused == Some(true))
        .and_then(|m| m.name.as_deref());

    let wayland_outputs = query_wayland_outputs();
    if let Some(geom) = select_output_geometry(&wayland_outputs, focused_name) {
        return geom;
    }

    if let Some(m) = monitors
        .iter()
        .find(|m| m.focused == Some(true))
        .or_else(|| monitors.first())
    {
        let (lw, lh, _scale) = hypr_monitor_logical_size(m);
        return (m.x, m.y, lw, lh);
    }
    (0, 0, 1920, 1080)
}

/// Prompt the user to select a region with `slurp`, returning `(x, y, w, h)` or `None` if cancelled.
pub fn select_region_slurp(border_color: &str, bg_color: &str) -> Result<Option<(i32, i32, u32, u32)>> {
    check_capture_dependencies(true)?;
    let out = Command::new("slurp")
        .args(["-d", "-c", border_color, "-b", bg_color, "-w", "2"])
        .output()
        .map_err(|e| WaytransError::Capture(format!("Failed to run slurp: {e}")))?;

    if !out.status.success() {
        return Ok(None);
    }
    let geom = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if geom.is_empty() {
        return Ok(None);
    }
    let Some((coords, dims)) = geom.split_once(' ') else {
        return Err(WaytransError::Capture(format!(
            "Unexpected slurp geometry: '{geom}'"
        )));
    };
    let Some((xs, ys)) = coords.split_once(',') else {
        return Err(WaytransError::Capture(format!(
            "Unexpected slurp coords: '{geom}'"
        )));
    };
    let Some((ws, hs)) = dims.split_once('x') else {
        return Err(WaytransError::Capture(format!(
            "Unexpected slurp dims: '{geom}'"
        )));
    };
    let x: i32 = xs.parse().map_err(|_| WaytransError::Capture("bad x".into()))?;
    let y: i32 = ys.parse().map_err(|_| WaytransError::Capture("bad y".into()))?;
    let w: u32 = ws.parse().map_err(|_| WaytransError::Capture("bad w".into()))?;
    let h: u32 = hs.parse().map_err(|_| WaytransError::Capture("bad h".into()))?;
    Ok(Some((x, y, w, h)))
}

/// Parse binary PPM (`P6`) bytes directly into a `Frame` with zero disk I/O.
pub fn parse_ppm_p6(bytes: &[u8]) -> Result<Frame> {
    if !bytes.starts_with(b"P6") {
        return Err(WaytransError::Capture("Invalid PPM header (expected P6)".into()));
    }
    let mut idx = 2usize;
    let mut tokens = Vec::with_capacity(3);
    while tokens.len() < 3 && idx < bytes.len() {
        // Skip whitespace and comments
        while idx < bytes.len() {
            let b = bytes[idx];
            if b == b'#' {
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    idx += 1;
                }
            } else if b.is_ascii_whitespace() {
                idx += 1;
            } else {
                break;
            }
        }
        let start = idx;
        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if start < idx {
            tokens.push(
                std::str::from_utf8(&bytes[start..idx])
                    .map_err(|_| WaytransError::Capture("Non-UTF8 PPM header".into()))?,
            );
        }
    }
    if tokens.len() != 3 {
        return Err(WaytransError::Capture("Incomplete PPM header".into()));
    }
    // Single whitespace byte separates maxval from binary pixel data
    if idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    let width: u32 = tokens[0]
        .parse()
        .map_err(|_| WaytransError::Capture("Invalid PPM width".into()))?;
    let height: u32 = tokens[1]
        .parse()
        .map_err(|_| WaytransError::Capture("Invalid PPM height".into()))?;
    let expected = (width as usize) * (height as usize) * 3;
    if bytes.len() < idx + expected {
        return Err(WaytransError::Capture("Truncated PPM payload".into()));
    }
    Ok(Frame::new(width, height, bytes[idx..idx + expected].to_vec()))
}

/// Wayland `grim` screen capture outputting raw PPM straight to stdout (no temp files).
pub struct GrimCapture {
    scan_x: i32,
    scan_y: i32,
    scan_w: u32,
    scan_h: u32,
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    scan_geometry: String,
}

impl GrimCapture {
    pub fn new(
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Self {
        let scan_geometry = format!("{scan_x},{scan_y} {scan_w}x{scan_h}");
        Self {
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            scan_geometry,
        }
    }
}

impl ScreenCapture for GrimCapture {
    fn capture(&mut self) -> Result<Frame> {
        let out = Command::new("grim")
            .args(["-s", "1", "-t", "ppm", "-g", &self.scan_geometry, "-"])
            .output()
            .map_err(|e| WaytransError::Capture(format!("grim failed: {e}")))?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(WaytransError::Capture(format!("grim exited with error: {err}")));
        }
        parse_ppm_p6(&out.stdout)
    }

    fn capture_fresh(&mut self, timeout: Duration) -> Result<Frame> {
        std::thread::sleep(timeout.min(Duration::from_millis(25)));
        self.capture()
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        (self.scan_x, self.scan_y, self.scan_w, self.scan_h)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        (self.mon_x, self.mon_y, self.mon_w, self.mon_h)
    }

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::CompositedIncludesOverlay
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CaptureBackendPreference {
    Auto,
    ExtCopy,
    Portal,
    Composited,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureOpenOptions {
    pub window_selector: Option<String>,
    pub preferred_window_identifiers: Vec<String>,
    pub region: Option<RegionSpec>,
    pub allow_composited: bool,
}

impl CaptureOpenOptions {
    pub fn with_window(mut self, selector: impl Into<String>) -> Self {
        self.window_selector = Some(selector.into());
        self
    }

    pub fn with_preferred_identifier(mut self, identifier: impl Into<String>) -> Self {
        self.preferred_window_identifiers.push(identifier.into());
        self
    }

    pub fn with_preferred_identifiers(
        mut self,
        identifiers: impl IntoIterator<Item = String>,
    ) -> Self {
        self.preferred_window_identifiers.extend(identifiers);
        self
    }

    pub fn with_region(mut self, region: RegionSpec) -> Self {
        self.region = Some(region);
        self
    }

    pub fn with_allow_composited(mut self, allow: bool) -> Self {
        self.allow_composited = allow;
        self
    }
}

pub enum WaylandCapture {
    ExtCopy(ExtToplevelCapture),
    Portal(PipeWirePortalCapture),
    Composited(GrimCapture),
}

impl WaylandCapture {
    pub fn open(
        preference: CaptureBackendPreference,
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Result<Self> {
        Self::open_with_options(
            preference,
            CaptureOpenOptions::default(),
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
        )
    }

    pub fn open_with_options(
        preference: CaptureBackendPreference,
        options: CaptureOpenOptions,
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Result<Self> {
        let fallback_monitor = (mon_x, mon_y, mon_w, mon_h);
        Self::open_with_backends(
            preference,
            &options,
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            |opts| ExtToplevelCapture::open(opts, fallback_monitor),
            PipeWirePortalCapture::connect,
            || check_capture_dependencies(false),
        )
    }

    #[cfg(test)]
    fn open_with<F, G>(
        preference: CaptureBackendPreference,
        options: CaptureOpenOptions,
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
        connect_portal: F,
        check_grim: G,
    ) -> Result<Self>
    where
        F: FnOnce(i32, i32, u32, u32, i32, i32, u32, u32) -> Result<PipeWirePortalCapture>,
        G: FnOnce() -> Result<()>,
    {
        Self::open_with_backends(
            preference,
            &options,
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            |_| {
                Err(WaytransError::Capture(
                    "ext-copy capture is unavailable in this opener".into(),
                ))
            },
            connect_portal,
            check_grim,
        )
    }

    fn open_with_backends<F, G, H>(
        preference: CaptureBackendPreference,
        options: &CaptureOpenOptions,
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
        connect_ext: F,
        connect_portal: G,
        check_grim: H,
    ) -> Result<Self>
    where
        F: FnOnce(&CaptureOpenOptions) -> Result<ExtToplevelCapture>,
        G: FnOnce(i32, i32, u32, u32, i32, i32, u32, u32) -> Result<PipeWirePortalCapture>,
        H: FnOnce() -> Result<()>,
    {
        match preference {
            CaptureBackendPreference::ExtCopy => connect_ext(options).map(Self::ExtCopy),
            CaptureBackendPreference::Portal => {
                let portal = connect_portal(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                )?;
                Ok(Self::Portal(portal))
            }
            CaptureBackendPreference::Composited => {
                if !options.allow_composited {
                    return Err(WaytransError::Capture(
                        "composited capture requires explicit opt-in via --capture-backend composited --allow-composited".into(),
                    ));
                }
                check_grim()?;
                Ok(Self::Composited(GrimCapture::new(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                )))
            }
            CaptureBackendPreference::Auto => {
                let ext_err = match connect_ext(options) {
                    Ok(ext) => return Ok(Self::ExtCopy(ext)),
                    Err(err) => err,
                };
                warn!("ext-copy capture unavailable ({ext_err}); falling back to window-only portal");
                match connect_portal(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                ) {
                    Ok(portal) => Ok(Self::Portal(portal)),
                    Err(portal_err) => Err(WaytransError::Capture(format!(
                        "ext-copy capture failed ({ext_err}), window-only portal capture failed ({portal_err}); composited fallback is disabled (use --capture-backend composited --allow-composited to opt in)"
                    ))),
                }
            }
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::ExtCopy(_) => "ext-copy",
            Self::Portal(_) => "portal",
            Self::Composited(_) => "composited",
        }
    }

    pub fn monitor_name(&self) -> Option<String> {
        match self {
            Self::ExtCopy(c) => c.monitor_name(),
            Self::Portal(c) => c.monitor_name(),
            Self::Composited(c) => {
                let (x, y, w, h) = c.monitor_geometry();
                get_monitor_for_point(x + (w / 2) as i32, y + (h / 2) as i32)
                    .and_then(|o| o.name)
            }
        }
    }

    pub fn target_window_identity(&self) -> Option<(String, String)> {
        match self {
            Self::ExtCopy(c) => c.target_window_identity(),
            Self::Portal(_) | Self::Composited(_) => None,
        }
    }

    pub fn drain_capture_events(&self) -> Vec<CaptureEvent> {
        match self {
            Self::ExtCopy(c) => c.drain_events(),
            Self::Portal(_) | Self::Composited(_) => Vec::new(),
        }
    }
}

impl ScreenCapture for WaylandCapture {
    fn capture(&mut self) -> Result<Frame> {
        match self {
            Self::ExtCopy(c) => c.capture(),
            Self::Portal(c) => c.capture(),
            Self::Composited(c) => c.capture(),
        }
    }

    fn capture_fresh(&mut self, timeout: Duration) -> Result<Frame> {
        match self {
            Self::ExtCopy(c) => c.capture_fresh(timeout),
            Self::Portal(c) => c.capture_fresh(timeout),
            Self::Composited(c) => c.capture_fresh(timeout),
        }
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        match self {
            Self::ExtCopy(c) => c.scan_geometry(),
            Self::Portal(c) => c.scan_geometry(),
            Self::Composited(c) => c.scan_geometry(),
        }
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        match self {
            Self::ExtCopy(c) => c.monitor_geometry(),
            Self::Portal(c) => c.monitor_geometry(),
            Self::Composited(c) => c.monitor_geometry(),
        }
    }

    fn capture_trust(&self) -> CaptureTrust {
        match self {
            Self::ExtCopy(c) => c.capture_trust(),
            Self::Portal(c) => c.capture_trust(),
            Self::Composited(c) => c.capture_trust(),
        }
    }

    fn occluding_rects(&self) -> Vec<Rect> {
        match self {
            Self::ExtCopy(c) => c.occluding_rects(),
            Self::Portal(c) => c.occluding_rects(),
            Self::Composited(_) => Vec::new(),
        }
    }

    fn target_window_focused(&self) -> bool {
        match self {
            Self::ExtCopy(c) => c.target_window_focused(),
            Self::Portal(c) => c.target_window_focused(),
            Self::Composited(_) => true,
        }
    }

    fn drain_capture_events(&mut self) -> Vec<CaptureEvent> {
        match self {
            Self::ExtCopy(c) => c.drain_events(),
            Self::Portal(_) | Self::Composited(_) => Vec::new(),
        }
    }

    fn frame_sequence(&self) -> Option<u64> {
        match self {
            Self::ExtCopy(c) => c.frame_sequence(),
            Self::Portal(c) => c.frame_sequence(),
            Self::Composited(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ppm_p6_header_and_pixels() {
        let mut bytes = b"P6\n# comment\n2 1\n255\n".to_vec();
        bytes.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        let f = parse_ppm_p6(&bytes).unwrap();
        assert_eq!(f.width, 2);
        assert_eq!(f.height, 1);
        assert_eq!(f.rgb, vec![10, 20, 30, 40, 50, 60]);
    }

    #[test]
    fn selects_focused_or_primary_output_geometry() {
        let outputs = vec![
            OutputGeometry {
                name: Some("DP-1".into()),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
            OutputGeometry {
                name: Some("HDMI-A-1".into()),
                x: 2560,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        assert_eq!(
            select_output_geometry(&outputs, Some("HDMI-A-1")),
            Some((2560, 0, 1920, 1080))
        );
        assert_eq!(
            select_output_geometry(&outputs, Some("MISSING")),
            Some((0, 0, 2560, 1440))
        );
        assert_eq!(
            select_output_geometry(&outputs, None),
            Some((0, 0, 2560, 1440))
        );
        assert_eq!(select_output_geometry(&[], None), None);
    }

    #[test]
    fn auto_capture_never_silently_selects_composited_when_portal_fails() {
        let err = WaylandCapture::open_with(
            CaptureBackendPreference::Auto,
            CaptureOpenOptions::default(),
            0,
            0,
            1920,
            1080,
            0,
            0,
            1920,
            1080,
            |_, _, _, _, _, _, _, _| Err(WaytransError::Capture("no portal".into())),
            || Ok(()),
        )
        .err()
        .expect("auto must fail instead of falling back to composited");
        match err {
            WaytransError::Capture(msg) => {
                assert!(msg.contains("no portal"), "{msg}");
                assert!(msg.contains("--allow-composited"), "{msg}");
            }
            other => panic!("expected capture error, got {other:?}"),
        }
    }

    #[test]
    fn composited_capture_requires_allow_composited() {
        let err = WaylandCapture::open_with_options(
            CaptureBackendPreference::Composited,
            CaptureOpenOptions::default(),
            0,
            0,
            1920,
            1080,
            0,
            0,
            1920,
            1080,
        )
        .err()
        .expect("composited must require explicit allow_composited");
        assert!(matches!(err, WaytransError::Capture(_)));
    }

    #[test]
    fn composited_capture_opens_when_allowed() {
        let capture = WaylandCapture::open_with(
            CaptureBackendPreference::Composited,
            CaptureOpenOptions::default().with_allow_composited(true),
            0,
            0,
            1920,
            1080,
            0,
            0,
            1920,
            1080,
            |_, _, _, _, _, _, _, _| Err(WaytransError::Capture("unused".into())),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(capture.backend_name(), "composited");
        assert_eq!(capture.capture_trust(), CaptureTrust::CompositedIncludesOverlay);
        assert_eq!(capture.scan_geometry(), (0, 0, 1920, 1080));
    }

    #[test]
    fn portal_only_mode_does_not_fallback_to_grim() {
        let err = WaylandCapture::open_with(
            CaptureBackendPreference::Portal,
            CaptureOpenOptions::default(),
            0,
            0,
            1920,
            1080,
            0,
            0,
            1920,
            1080,
            |_, _, _, _, _, _, _, _| Err(WaytransError::Capture("portal rejected".into())),
            || Ok(()),
        )
        .err()
        .expect("portal-only mode should fail");
        assert!(matches!(err, WaytransError::Capture(_)));
    }

    #[test]
    fn matches_hypr_window_for_stream_by_size_scale_and_preference() {
        let monitors = vec![
            HyprMonitorInfo {
                id: 0,
                name: Some("DP-2".into()),
                x: 0,
                y: 0,
                logical_width: 1920,
                logical_height: 1080,
                scale: 1.0,
                focused: true,
                active_workspace_id: Some(1),
            },
            HyprMonitorInfo {
                id: 1,
                name: Some("HDMI-A-1".into()),
                x: 1920,
                y: 0,
                logical_width: 1920,
                logical_height: 1080,
                scale: 1.5,
                focused: false,
                active_workspace_id: Some(2),
            },
        ];
        let clients = vec![
            HyprWindowInfo {
                address: "0xpersona4".into(),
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
            },
            HyprWindowInfo {
                address: "0xhidpi".into(),
                x: 2000,
                y: 100,
                width: 1000,
                height: 600,
                monitor_id: 1,
                workspace_id: Some(2),
                mapped: true,
                hidden: false,
                floating: false,
                pinned: false,
                focus_history_id: 1,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xdup_bg".into(),
                x: 10,
                y: 10,
                width: 800,
                height: 600,
                monitor_id: 0,
                workspace_id: Some(5),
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
            },
            HyprWindowInfo {
                address: "0xdup_fg".into(),
                x: 100,
                y: 100,
                width: 800,
                height: 600,
                monitor_id: 0,
                workspace_id: Some(1),
                mapped: true,
                hidden: false,
                floating: false,
                pinned: false,
                focus_history_id: 2,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xdup_fg_recent".into(),
                x: 200,
                y: 120,
                width: 800,
                height: 600,
                monitor_id: 0,
                workspace_id: Some(1),
                mapped: true,
                hidden: false,
                floating: false,
                pinned: false,
                focus_history_id: 1,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
        ];

        let p4 = match_hypr_window_for_stream(&clients, &monitors, 1356, 836, None);
        assert_eq!(p4.len(), 1);
        assert_eq!(p4[0].address, "0xpersona4");
        assert_eq!((p4[0].x, p4[0].y), (282, 142));

        let hidpi = match_hypr_window_for_stream(&clients, &monitors, 1500, 900, None);
        assert_eq!(hidpi.len(), 1);
        assert_eq!(hidpi[0].address, "0xhidpi");

        let locked = match_hypr_window_for_stream(&clients, &monitors, 1600, 900, Some("0xpersona4"));
        assert_eq!(locked.len(), 1);
        assert_eq!(locked[0].address, "0xpersona4");

        let tied = match_hypr_window_for_stream(&clients, &monitors, 800, 600, None);
        assert_eq!(tied.len(), 3);
        assert_eq!(tied[0].address, "0xdup_fg_recent");
        assert_eq!(tied[1].address, "0xdup_fg");
        assert_eq!(tied[2].address, "0xdup_bg");
    }

    #[test]
    fn selects_output_for_point() {
        let outputs = vec![
            OutputGeometry {
                name: Some("DP-2".into()),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            OutputGeometry {
                name: Some("HDMI-A-1".into()),
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        assert_eq!(
            select_output_for_point(&outputs, 282, 142).and_then(|o| o.name),
            Some("DP-2".into())
        );
        assert_eq!(
            select_output_for_point(&outputs, 2000, 100).and_then(|o| o.name),
            Some("HDMI-A-1".into())
        );
        assert_eq!(select_output_for_point(&outputs, 5000, 100), None);
    }

    #[test]
    fn match_hypr_window_recovers_when_preferred_address_no_longer_matches_stream_size() {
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
        let clients = vec![
            HyprWindowInfo {
                address: "0xunity".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                monitor_id: 0,
                workspace_id: Some(3),
                mapped: true,
                hidden: false,
                floating: false,
                pinned: false,
                focus_history_id: 2,
                fullscreen: 2,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xpersona4".into(),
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
                focus_history_id: 0,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
        ];

        let recovered = match_hypr_window_for_stream(&clients, &monitors, 1356, 836, Some("0xunity"));
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].address, "0xpersona4");

        let lag = match_hypr_window_for_stream(&clients, &monitors, 1600, 900, Some("0xpersona4"));
        assert_eq!(lag.len(), 1);
        assert_eq!(lag[0].address, "0xpersona4");
    }

    #[test]
    fn parses_hypr_clients_with_special_workspace_missing_id() {
        let json = br#"[
            {
                "address": "0xspecial",
                "at": [0, 0],
                "size": [1200, 800],
                "monitor": 0,
                "workspace": {
                    "address": "special:special",
                    "type": "special",
                    "name": "special:special"
                },
                "mapped": true,
                "hidden": false,
                "focusHistoryID": 4,
                "fullscreen": 0
            },
            {
                "address": "0xpersona4",
                "at": [282, 142],
                "size": [1356, 836],
                "monitor": 0,
                "workspace": {
                    "id": 4,
                    "name": "4"
                },
                "mapped": true,
                "hidden": false,
                "focusHistoryID": 0,
                "fullscreen": 0
            }
        ]"#;
        let parsed = parse_hypr_windows_json(json);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].address, "0xspecial");
        assert_eq!(parsed[0].workspace_id, None);
        assert_eq!(parsed[1].address, "0xpersona4");
        assert_eq!(parsed[1].workspace_id, Some(4));
        assert_eq!((parsed[1].x, parsed[1].y, parsed[1].width, parsed[1].height), (282, 142, 1356, 836));
    }

    #[test]
    fn compute_hypr_occluding_rects_ignores_unfocused_floating_window_over_fullscreen() {
        let mut target = HyprWindowInfo {
            address: "0xgame".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            monitor_id: 0,
            workspace_id: Some(1),
            mapped: true,
            hidden: false,
            floating: false,
            pinned: false,
            focus_history_id: 1,
            fullscreen: 1,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        };
        let mut floating = HyprWindowInfo {
            address: "0xchat".into(),
            x: 100,
            y: 100,
            width: 400,
            height: 300,
            monitor_id: 0,
            workspace_id: Some(1),
            mapped: true,
            hidden: false,
            floating: true,
            pinned: false,
            focus_history_id: 5,
            fullscreen: 0,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        };
        let clients = vec![target.clone(), floating.clone()];
        let (rects, _) = compute_hypr_occluding_rects(&clients, "0xgame", (0, 0), (1920, 1080));
        assert!(rects.is_empty());

        floating.focus_history_id = 0;
        let focused_clients = vec![target.clone(), floating.clone()];
        let (rects, _) =
            compute_hypr_occluding_rects(&focused_clients, "0xgame", (0, 0), (1920, 1080));
        assert_eq!(
            rects,
            vec![Rect {
                left: 100,
                top: 100,
                right: 500,
                bottom: 400,
            }]
        );

        floating.focus_history_id = 5;
        floating.pinned = true;
        let pinned_clients = vec![target.clone(), floating.clone()];
        let (rects, _) =
            compute_hypr_occluding_rects(&pinned_clients, "0xgame", (0, 0), (1920, 1080));
        assert_eq!(
            rects,
            vec![Rect {
                left: 100,
                top: 100,
                right: 500,
                bottom: 400,
            }]
        );

        target.workspace_id = None;
        let mut none_window = floating;
        none_window.pinned = false;
        none_window.workspace_id = None;
        none_window.focus_history_id = 0;
        let (rects, _) = compute_hypr_occluding_rects(
            &[target, none_window],
            "0xgame",
            (0, 0),
            (1920, 1080),
        );
        assert!(rects.is_empty());
    }

    #[test]
    fn compute_hypr_occluding_rects_does_not_match_distinct_special_workspaces() {
        let target = HyprWindowInfo {
            address: "0xgame".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            monitor_id: 0,
            workspace_id: Some(-99),
            mapped: true,
            hidden: false,
            floating: false,
            pinned: false,
            focus_history_id: 2,
            fullscreen: 0,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        };
        let mut overlay = HyprWindowInfo {
            address: "0xchat".into(),
            x: 100,
            y: 100,
            width: 400,
            height: 300,
            monitor_id: 0,
            workspace_id: Some(-98),
            mapped: true,
            hidden: false,
            floating: true,
            pinned: false,
            focus_history_id: 0,
            fullscreen: 0,
            stable_id: None,
            title: String::new(),
            class: String::new(),
            initial_title: String::new(),
            initial_class: String::new(),
        };
        let (rects, _) = compute_hypr_occluding_rects(
            &[target.clone(), overlay.clone()],
            "0xgame",
            (0, 0),
            (1920, 1080),
        );
        assert!(rects.is_empty());

        overlay.workspace_id = Some(-99);
        let (rects, _) = compute_hypr_occluding_rects(
            &[target, overlay],
            "0xgame",
            (0, 0),
            (1920, 1080),
        );
        assert_eq!(
            rects,
            vec![Rect {
                left: 100,
                top: 100,
                right: 500,
                bottom: 400,
            }]
        );
    }

    #[test]
    fn compute_hypr_occluding_rects_returns_exact_overlap_for_floating_foreground_window() {
        let clients = vec![
            HyprWindowInfo {
                address: "0xgame".into(),
                x: 200,
                y: 100,
                width: 1280,
                height: 720,
                monitor_id: 0,
                workspace_id: Some(1),
                mapped: true,
                hidden: false,
                floating: false,
                pinned: false,
                focus_history_id: 1,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xchat".into(),
                x: 1100,
                y: 500,
                width: 600,
                height: 400,
                monitor_id: 0,
                workspace_id: Some(1),
                mapped: true,
                hidden: false,
                floating: true,
                pinned: false,
                focus_history_id: 0,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xother_ws".into(),
                x: 250,
                y: 150,
                width: 400,
                height: 400,
                monitor_id: 0,
                workspace_id: Some(2),
                mapped: true,
                hidden: false,
                floating: true,
                pinned: false,
                focus_history_id: 0,
                fullscreen: 0,
                stable_id: None,
                title: String::new(),
                class: String::new(),
                initial_title: String::new(),
                initial_class: String::new(),
            },
            HyprWindowInfo {
                address: "0xbehind".into(),
                x: 250,
                y: 150,
                width: 400,
                height: 400,
                monitor_id: 0,
                workspace_id: Some(1),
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
            },
        ];

        let (rects, focused) =
            compute_hypr_occluding_rects(&clients, "0xgame", (0, 0), (1920, 1080));
        assert!(!focused);
        assert_eq!(
            rects,
            vec![Rect {
                left: 1100,
                top: 500,
                right: 1480,
                bottom: 820,
            }]
        );
    }
}
