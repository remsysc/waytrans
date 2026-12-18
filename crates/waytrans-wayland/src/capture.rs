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
use waytrans_core::{Frame, Result, ScreenCapture, WaytransError};

use crate::portal::PipeWirePortalCapture;

#[derive(Deserialize)]
struct HyprMonitor {
    name: Option<String>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: Option<f64>,
    transform: Option<i32>,
    focused: Option<bool>,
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
    if !which_exists("hyprctl") {
        return None;
    }
    let out = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let win: HyprActiveWindow = serde_json::from_slice(&out.stdout).ok()?;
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
    if !which_exists("hyprctl") {
        return out;
    }
    let Ok(cmd) = Command::new("hyprctl").args(["clients", "-j"]).output() else {
        return out;
    };
    if !cmd.status.success() {
        return out;
    }
    let Ok(clients) = serde_json::from_slice::<Vec<HyprActiveWindow>>(&cmd.stdout) else {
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
    if !which_exists("hyprctl") {
        return Vec::new();
    }
    let Ok(out) = Command::new("hyprctl").args(["monitors", "-j"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    serde_json::from_slice::<Vec<HyprMonitor>>(&out.stdout).unwrap_or_default()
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

pub(crate) fn which_exists(cmd: &str) -> bool {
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
        let scale = m.scale.filter(|&s| s > 0.0).unwrap_or(1.0);
        let mut raw_w = m.width;
        let mut raw_h = m.height;
        if matches!(m.transform.unwrap_or(0), 1 | 3 | 5 | 7) {
            std::mem::swap(&mut raw_w, &mut raw_h);
        }
        let lw = ((raw_w as f64 / scale).round() as i32).max(1) as u32;
        let lh = ((raw_h as f64 / scale).round() as i32).max(1) as u32;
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

    fn captures_own_overlay(&self) -> bool {
        true
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CaptureBackendPreference {
    Auto,
    Portal,
    Grim,
}

/// Active Wayland capture backend: overlay-excluding PipeWire portal or `grim` fallback.
pub enum WaylandCapture {
    Portal(PipeWirePortalCapture),
    Grim(GrimCapture),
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
        Self::open_with(
            preference,
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            PipeWirePortalCapture::connect,
            || check_capture_dependencies(false),
        )
    }

    fn open_with<F, G>(
        preference: CaptureBackendPreference,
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
        match preference {
            CaptureBackendPreference::Grim => {
                check_grim()?;
                Ok(Self::Grim(GrimCapture::new(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                )))
            }
            CaptureBackendPreference::Portal => {
                let portal = connect_portal(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                )?;
                Ok(Self::Portal(portal))
            }
            CaptureBackendPreference::Auto => {
                match connect_portal(
                    scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                ) {
                    Ok(portal) => Ok(Self::Portal(portal)),
                    Err(portal_err) => {
                        warn!(
                            "Portal PipeWire capture unavailable ({portal_err}); falling back to grim"
                        );
                        check_grim().map_err(|grim_err| {
                            WaytransError::Capture(format!(
                                "Portal capture failed ({portal_err}) and grim fallback unavailable ({grim_err})"
                            ))
                        })?;
                        Ok(Self::Grim(GrimCapture::new(
                            scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
                        )))
                    }
                }
            }
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Portal(_) => "portal",
            Self::Grim(_) => "grim",
        }
    }
}

impl ScreenCapture for WaylandCapture {
    fn capture(&mut self) -> Result<Frame> {
        match self {
            Self::Portal(c) => c.capture(),
            Self::Grim(c) => c.capture(),
        }
    }

    fn capture_fresh(&mut self, timeout: Duration) -> Result<Frame> {
        match self {
            Self::Portal(c) => c.capture_fresh(timeout),
            Self::Grim(c) => c.capture_fresh(timeout),
        }
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        match self {
            Self::Portal(c) => c.scan_geometry(),
            Self::Grim(c) => c.scan_geometry(),
        }
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        match self {
            Self::Portal(c) => c.monitor_geometry(),
            Self::Grim(c) => c.monitor_geometry(),
        }
    }

    fn captures_own_overlay(&self) -> bool {
        match self {
            Self::Portal(c) => c.captures_own_overlay(),
            Self::Grim(c) => c.captures_own_overlay(),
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
    fn auto_capture_falls_back_to_grim_when_portal_fails() {
        let capture = WaylandCapture::open_with(
            CaptureBackendPreference::Auto,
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
        .unwrap();
        assert_eq!(capture.backend_name(), "grim");
        assert!(capture.captures_own_overlay());
        assert_eq!(capture.scan_geometry(), (0, 0, 1920, 1080));
    }

    #[test]
    fn portal_only_mode_does_not_fallback_to_grim() {
        let err = WaylandCapture::open_with(
            CaptureBackendPreference::Portal,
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
}
