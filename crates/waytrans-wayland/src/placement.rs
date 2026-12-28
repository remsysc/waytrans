use std::env;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Deserialize;
use waytrans_core::{Rect, RegionSpec};

use crate::capture::{
    compute_hypr_occluding_rects, query_hypr_monitors_info, try_parse_hypr_windows_json,
    which_exists, HyprMonitorInfo, HyprWindowInfo,
};

fn hypr_runtime_dir() -> Option<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn hypr_instance_signature() -> Option<String> {
    env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn hypr_ipc_paths() -> Option<(PathBuf, PathBuf)> {
    let signature = hypr_instance_signature()?;
    let runtime = hypr_runtime_dir();
    if let Some(rt) = runtime {
        let primary = rt.join("hypr").join(&signature);
        let ipc = primary.join(".socket.sock");
        let events = primary.join(".socket2.sock");
        if ipc.exists() || events.exists() || primary.exists() {
            return Some((ipc, events));
        }
    }
    let legacy = PathBuf::from("/tmp/hypr").join(&signature);
    let ipc = legacy.join(".socket.sock");
    let events = legacy.join(".socket2.sock");
    if ipc.exists() || events.exists() {
        return Some((ipc, events));
    }
    hypr_runtime_dir().map(|rt| {
        let dir = rt.join("hypr").join(signature);
        (dir.join(".socket.sock"), dir.join(".socket2.sock"))
    })
}

pub fn hypr_ipc_status() -> (bool, bool) {
    match hypr_ipc_paths() {
        Some((ipc, events)) => (ipc.exists(), events.exists()),
        None => (false, false),
    }
}

pub fn hypr_ipc_request(command: &str) -> Option<Vec<u8>> {
    let (ipc_path, _) = hypr_ipc_paths()?;
    let mut stream = std::os::unix::net::UnixStream::connect(&ipc_path).ok()?;
    let timeout = Some(Duration::from_millis(750));
    stream.set_read_timeout(timeout).ok()?;
    stream.set_write_timeout(timeout).ok()?;
    stream.write_all(command.as_bytes()).ok()?;
    let _ = stream.shutdown(Shutdown::Write);
    let mut output = Vec::new();
    stream.read_to_end(&mut output).ok()?;
    Some(output)
}

fn hypr_query_json(socket_command: &str, hyprctl_args: &[&str]) -> Option<Vec<u8>> {
    if let Some(bytes) = hypr_ipc_request(socket_command) {
        if !bytes.is_empty() {
            return Some(bytes);
        }
    }
    if !which_exists("hyprctl") {
        return None;
    }
    let output = Command::new("hyprctl").args(hyprctl_args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

pub(crate) fn hypr_query_clients_bytes() -> Option<Vec<u8>> {
    hypr_query_json("j/clients", &["clients", "-j"])
}

pub(crate) fn hypr_query_monitors_bytes() -> Option<Vec<u8>> {
    hypr_query_json("j/monitors", &["monitors", "-j"])
}

pub(crate) fn hypr_query_activewindow_bytes() -> Option<Vec<u8>> {
    hypr_query_json("j/activewindow", &["activewindow", "-j"])
}

#[derive(Deserialize)]
struct HyprActiveStable {
    #[serde(rename = "stableId", default)]
    stable_id: Option<String>,
}

pub fn hypr_active_window_stable_id() -> Option<String> {
    let bytes = hypr_query_activewindow_bytes()?;
    let parsed: HyprActiveStable = serde_json::from_slice(&bytes).ok()?;
    parsed.stable_id.filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, PartialEq)]
pub struct HyprPlacementState {
    pub window_rect: Option<(i32, i32, u32, u32)>,
    pub monitor_rect: Option<(i32, i32, u32, u32)>,
    pub monitor_name: Option<String>,
    pub occluding_rects: Vec<Rect>,
    pub target_focused: bool,
    pub closed: bool,
    pub clients: Vec<HyprWindowInfo>,
    pub monitors: Vec<HyprMonitorInfo>,
}

impl Default for HyprPlacementState {
    fn default() -> Self {
        Self {
            window_rect: None,
            monitor_rect: None,
            monitor_name: None,
            occluding_rects: Vec::new(),
            target_focused: true,
            closed: false,
            clients: Vec::new(),
            monitors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyprSocket2Event {
    OpenWindow { address: String },
    CloseWindow { address: String },
    MoveWindow { address: String },
    MoveWindowV2 {
        address: String,
        workspace: Option<i32>,
        x: Option<i32>,
        y: Option<i32>,
    },
    ResizeWindow { address: String },
    Fullscreen { active: bool },
    Workspace,
    ActiveWindow,
    ActiveSpecial,
    FocusedMon,
    ToggleGroup,
    MoveIntoGroup,
    MoveOutOfGroup,
    ChangeGroupActive,
    ChangeFloatingMode { address: String },
    Pin { address: String },
    MonitorAdded { name: String },
    MonitorRemoved { name: String },
}

fn event_address(payload: &str) -> String {
    payload
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub fn parse_hypr_socket2_line(line: &str) -> Option<HyprSocket2Event> {
    let trimmed = line.trim_end_matches(['\r', '\n']).trim();
    if trimmed.is_empty() {
        return None;
    }
    let (name, payload) = trimmed.split_once(">>")?;
    let payload = payload.trim();
    match name.trim() {
        "openwindow" => Some(HyprSocket2Event::OpenWindow {
            address: event_address(payload),
        }),
        "closewindow" => Some(HyprSocket2Event::CloseWindow {
            address: event_address(payload),
        }),
        "movewindow" => Some(HyprSocket2Event::MoveWindow {
            address: event_address(payload),
        }),
        "movewindowv2" => {
            let mut parts = payload.split(',');
            let address = parts.next().unwrap_or_default().trim().to_string();
            let workspace = parts.next().and_then(|s| s.trim().parse().ok());
            let x = parts.next().and_then(|s| s.trim().parse().ok());
            let y = parts.next().and_then(|s| s.trim().parse().ok());
            Some(HyprSocket2Event::MoveWindowV2 {
                address,
                workspace,
                x,
                y,
            })
        }
        "resizewindow" => Some(HyprSocket2Event::ResizeWindow {
            address: event_address(payload),
        }),
        "fullscreen" => Some(HyprSocket2Event::Fullscreen {
            active: payload.trim() == "1",
        }),
        "workspace" | "workspacev2" => Some(HyprSocket2Event::Workspace),
        "activewindow" | "activewindowv2" => Some(HyprSocket2Event::ActiveWindow),
        "activespecial" | "activespecialv2" => Some(HyprSocket2Event::ActiveSpecial),
        "focusedmon" | "focusedmonv2" => Some(HyprSocket2Event::FocusedMon),
        "togglegroup" => Some(HyprSocket2Event::ToggleGroup),
        "moveintogroup" => Some(HyprSocket2Event::MoveIntoGroup),
        "moveoutofgroup" => Some(HyprSocket2Event::MoveOutOfGroup),
        "changegroupactive" => Some(HyprSocket2Event::ChangeGroupActive),
        "changefloatingmode" => Some(HyprSocket2Event::ChangeFloatingMode {
            address: event_address(payload),
        }),
        "pin" => Some(HyprSocket2Event::Pin {
            address: event_address(payload),
        }),
        "monitoradded" | "monitoraddedv2" => Some(HyprSocket2Event::MonitorAdded {
            name: event_address(payload),
        }),
        "monitorremoved" => Some(HyprSocket2Event::MonitorRemoved {
            name: event_address(payload),
        }),
        _ => None,
    }
}

pub fn find_hypr_window_by_stable_id<'a>(
    clients: &'a [HyprWindowInfo],
    identifier: &str,
) -> Option<&'a HyprWindowInfo> {
    clients
        .iter()
        .find(|client| client.stable_id.as_deref() == Some(identifier))
}

fn apply_hypr_placement_update(
    identifier: &str,
    shared: &Arc<Mutex<HyprPlacementState>>,
    clients_bytes: Option<&[u8]>,
    monitors: Vec<HyprMonitorInfo>,
) {
    let Some(bytes) = clients_bytes else {
        return;
    };
    let Some(clients) = try_parse_hypr_windows_json(bytes) else {
        return;
    };
    let mut state = shared.lock().unwrap();
    state.clients = clients.clone();
    state.monitors = monitors.clone();
    if let Some(client) = find_hypr_window_by_stable_id(&clients, identifier) {
        let monitor = monitors.iter().find(|m| m.id == client.monitor_id);
        let monitor_rect = monitor
            .map(|m| (m.x, m.y, m.logical_width, m.logical_height))
            .unwrap_or((
                client.x,
                client.y,
                client.width.max(1),
                client.height.max(1),
            ));
        let (occluding_rects, target_focused) = compute_hypr_occluding_rects(
            &clients,
            &client.address,
            (monitor_rect.0, monitor_rect.1),
            (monitor_rect.2, monitor_rect.3),
        );
        state.window_rect = Some((client.x, client.y, client.width, client.height));
        state.monitor_rect = Some(monitor_rect);
        state.monitor_name = monitor.and_then(|m| m.name.clone());
        state.occluding_rects = occluding_rects;
        state.target_focused = target_focused;
        state.closed = false;
    } else {
        state.window_rect = None;
        state.occluding_rects.clear();
        state.target_focused = false;
        state.closed = true;
    }
}

fn refresh_hypr_placement(identifier: &str, shared: &Arc<Mutex<HyprPlacementState>>) {
    let clients_bytes = hypr_query_clients_bytes();
    let monitors = query_hypr_monitors_info();
    apply_hypr_placement_update(identifier, shared, clients_bytes.as_deref(), monitors);
}

pub struct HyprPlacementTracker {
    shared: Arc<Mutex<HyprPlacementState>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl HyprPlacementTracker {
    pub fn start(target_identifier: impl Into<String>) -> std::result::Result<Self, String> {
        let identifier = target_identifier.into();
        let Some((_, event_path)) = hypr_ipc_paths() else {
            return Err("Hyprland IPC environment is unavailable".to_string());
        };
        let mut stream =
            std::os::unix::net::UnixStream::connect(&event_path).map_err(|err| {
                format!(
                    "Failed to connect Hyprland event socket {}: {err}",
                    event_path.display()
                )
            })?;
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .map_err(|err| format!("Failed to set Hyprland event timeout: {err}"))?;
        let shared = Arc::new(Mutex::new(HyprPlacementState::default()));
        refresh_hypr_placement(&identifier, &shared);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_shared = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("waytrans-hypr-placement".into())
            .spawn(move || {
                let mut pending = Vec::new();
                let mut chunk = [0u8; 4096];
                while !thread_stop.load(Ordering::Relaxed) {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            pending.extend_from_slice(&chunk[..n]);
                            let mut refresh = false;
                            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                                let raw: Vec<u8> = pending.drain(..=pos).collect();
                                let line = String::from_utf8_lossy(&raw);
                                if parse_hypr_socket2_line(&line).is_some() {
                                    refresh = true;
                                }
                            }
                            if refresh {
                                refresh_hypr_placement(&identifier, &thread_shared);
                            }
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| format!("Failed to spawn Hyprland placement thread: {err}"))?;
        Ok(Self {
            shared,
            stop,
            worker: Some(worker),
        })
    }

    pub fn shared_state(&self) -> Arc<Mutex<HyprPlacementState>> {
        Arc::clone(&self.shared)
    }

    pub fn snapshot(&self) -> HyprPlacementState {
        self.shared.lock().unwrap().clone()
    }
}

impl Drop for HyprPlacementTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToplevelEntry {
    pub identifier: String,
    pub app_id: String,
    pub title: String,
    pub hypr_address: Option<String>,
    pub geometry: Option<(i32, i32, u32, u32)>,
    pub monitor_name: Option<String>,
    pub focused: bool,
    pub fullscreen: bool,
}

fn no_windows_error() -> String {
    "No capturable Wayland toplevel windows are currently available".to_string()
}

pub fn select_target_toplevel<'a>(
    entries: &'a [ToplevelEntry],
    window_selector: Option<&str>,
    active_identifier: Option<&str>,
    preferred_identifiers: &[String],
) -> std::result::Result<&'a ToplevelEntry, String> {
    if entries.is_empty() {
        return Err(no_windows_error());
    }
    if let Some(selector) = window_selector.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(entry) = entries.iter().find(|e| e.identifier == selector) {
            return Ok(entry);
        }
        let selector_lower = selector.to_ascii_lowercase();
        if let Some(entry) = entries
            .iter()
            .find(|e| e.app_id.to_ascii_lowercase() == selector_lower)
        {
            return Ok(entry);
        }
        if let Some(entry) = entries.iter().find(|e| {
            e.app_id.to_ascii_lowercase().contains(&selector_lower)
                || e.title.to_ascii_lowercase().contains(&selector_lower)
        }) {
            return Ok(entry);
        }
        let mut message = format!("No window matches selector '{selector}'. Available windows:");
        for entry in entries {
            message.push_str(&format!(
                "\n  identifier={} app_id={} title={}",
                entry.identifier, entry.app_id, entry.title
            ));
        }
        return Err(message);
    }
    if let Some(active) = active_identifier {
        if let Some(entry) = entries.iter().find(|e| e.identifier == active) {
            return Ok(entry);
        }
    }
    if let Some(entry) = entries.iter().find(|e| e.focused) {
        return Ok(entry);
    }
    for preferred in preferred_identifiers {
        if let Some(entry) = entries.iter().find(|e| e.identifier == *preferred) {
            return Ok(entry);
        }
    }
    if let Some(entry) = entries.iter().find(|e| {
        !e.identifier.is_empty() || !e.app_id.is_empty() || !e.title.is_empty()
    }) {
        return Ok(entry);
    }
    entries.first().ok_or_else(no_windows_error)
}

pub fn find_single_window_containing_rect<'a>(
    clients: &'a [HyprWindowInfo],
    monitors: &[HyprMonitorInfo],
    region: (i32, i32, u32, u32),
) -> Option<(&'a HyprWindowInfo, RegionSpec)> {
    let (rx, ry, rw, rh) = region;
    if rw == 0 || rh == 0 {
        return None;
    }
    let rx0 = rx as i64;
    let ry0 = ry as i64;
    let rx1 = rx0 + rw as i64;
    let ry1 = ry0 + rh as i64;
    let region_area = (rw as i64) * (rh as i64);
    let mut candidates: Vec<(&HyprWindowInfo, RegionSpec)> = Vec::new();
    for client in clients {
        if client
            .stable_id
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true)
        {
            continue;
        }
        if !client.mapped || client.hidden || client.width == 0 || client.height == 0 {
            continue;
        }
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
        let cx0 = client.x as i64;
        let cy0 = client.y as i64;
        let cx1 = cx0 + client.width as i64;
        let cy1 = cy0 + client.height as i64;
        let ix0 = rx0.max(cx0);
        let iy0 = ry0.max(cy0);
        let ix1 = rx1.min(cx1);
        let iy1 = ry1.min(cy1);
        if ix1 <= ix0 || iy1 <= iy0 {
            continue;
        }
        let intersection = (ix1 - ix0) * (iy1 - iy0);
        if intersection * 5 < region_area * 4 {
            continue;
        }
        let Some(spec) = RegionSpec::from_window_subrect(
            (client.x, client.y, client.width, client.height),
            region,
        ) else {
            continue;
        };
        candidates.push((client, spec));
    }
    candidates.sort_by_key(|(client, _)| {
        (
            client.focus_history_id,
            if client.floating || client.fullscreen > 0 {
                0
            } else {
                1
            },
        )
    });
    candidates.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::HyprWindowInfo;

    fn window(address: &str, stable_id: Option<&str>) -> HyprWindowInfo {
        HyprWindowInfo {
            address: address.into(),
            x: 100,
            y: 80,
            width: 1000,
            height: 700,
            monitor_id: 0,
            workspace_id: Some(1),
            mapped: true,
            hidden: false,
            floating: false,
            pinned: false,
            focus_history_id: 0,
            fullscreen: 0,
            stable_id: stable_id.map(str::to_string),
            title: "Game".into(),
            class: "game".into(),
            initial_title: "Game".into(),
            initial_class: "game".into(),
        }
    }

    fn monitor() -> HyprMonitorInfo {
        HyprMonitorInfo {
            id: 0,
            name: Some("DP-1".into()),
            x: 0,
            y: 0,
            logical_width: 1920,
            logical_height: 1080,
            scale: 1.0,
            focused: true,
            active_workspace_id: Some(1),
        }
    }

    fn entry(identifier: &str, app_id: &str, title: &str, focused: bool) -> ToplevelEntry {
        ToplevelEntry {
            identifier: identifier.into(),
            app_id: app_id.into(),
            title: title.into(),
            hypr_address: None,
            geometry: None,
            monitor_name: None,
            focused,
            fullscreen: false,
        }
    }

    #[test]
    fn joins_window_by_identifier_equal_stable_id_only() {
        let clients = vec![
            window("0xwire", Some("wire-id")),
            window("0xstable", Some("stable-42")),
            window("0xnostable", None),
        ];
        let joined = find_hypr_window_by_stable_id(&clients, "stable-42").unwrap();
        assert_eq!(joined.address, "0xstable");
        assert_eq!(joined.stable_id.as_deref(), Some("stable-42"));
        assert!(find_hypr_window_by_stable_id(&clients, "0xstable").is_none());
        assert!(find_hypr_window_by_stable_id(&clients, "stable").is_none());
    }

    #[test]
    fn parses_socket2_event_lines() {
        assert_eq!(
            parse_hypr_socket2_line("openwindow>>55a1,1,kitty,Terminal\n"),
            Some(HyprSocket2Event::OpenWindow {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("closewindow>>55a1"),
            Some(HyprSocket2Event::CloseWindow {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("movewindow>>55a1,120 80"),
            Some(HyprSocket2Event::MoveWindow {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("movewindowv2>>55a1,2,320,240"),
            Some(HyprSocket2Event::MoveWindowV2 {
                address: "55a1".into(),
                workspace: Some(2),
                x: Some(320),
                y: Some(240),
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("resizewindow>>55a1,1280 720"),
            Some(HyprSocket2Event::ResizeWindow {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("fullscreen>>1"),
            Some(HyprSocket2Event::Fullscreen { active: true })
        );
        assert_eq!(
            parse_hypr_socket2_line("workspacev2>>2,2"),
            Some(HyprSocket2Event::Workspace)
        );
        assert_eq!(
            parse_hypr_socket2_line("activewindowv2>>55a1"),
            Some(HyprSocket2Event::ActiveWindow)
        );
        assert_eq!(
            parse_hypr_socket2_line("activespecial>>special:special,DP-1"),
            Some(HyprSocket2Event::ActiveSpecial)
        );
        assert_eq!(
            parse_hypr_socket2_line("activespecialv2>>special:special,DP-1"),
            Some(HyprSocket2Event::ActiveSpecial)
        );
        assert_eq!(
            parse_hypr_socket2_line("focusedmon>>DP-1,2"),
            Some(HyprSocket2Event::FocusedMon)
        );
        assert_eq!(
            parse_hypr_socket2_line("focusedmonv2>>DP-1,2"),
            Some(HyprSocket2Event::FocusedMon)
        );
        assert_eq!(
            parse_hypr_socket2_line("togglegroup>>"),
            Some(HyprSocket2Event::ToggleGroup)
        );
        assert_eq!(
            parse_hypr_socket2_line("moveintogroup>>55a1"),
            Some(HyprSocket2Event::MoveIntoGroup)
        );
        assert_eq!(
            parse_hypr_socket2_line("moveoutofgroup>>55a1"),
            Some(HyprSocket2Event::MoveOutOfGroup)
        );
        assert_eq!(
            parse_hypr_socket2_line("changegroupactive>>55a1"),
            Some(HyprSocket2Event::ChangeGroupActive)
        );
        assert_eq!(
            parse_hypr_socket2_line("changefloatingmode>>55a1,1"),
            Some(HyprSocket2Event::ChangeFloatingMode {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("pin>>55a1,1"),
            Some(HyprSocket2Event::Pin {
                address: "55a1".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("monitoradded>>DP-2"),
            Some(HyprSocket2Event::MonitorAdded {
                name: "DP-2".into()
            })
        );
        assert_eq!(
            parse_hypr_socket2_line("monitorremoved>>DP-2"),
            Some(HyprSocket2Event::MonitorRemoved {
                name: "DP-2".into()
            })
        );
        assert_eq!(parse_hypr_socket2_line("ignored>>value"), None);
        assert_eq!(parse_hypr_socket2_line(""), None);
    }

    #[test]
    fn placement_refresh_preserves_state_on_transient_ipc_failure() {
        let shared = Arc::new(Mutex::new(HyprPlacementState {
            window_rect: Some((10, 20, 300, 400)),
            monitor_rect: Some((0, 0, 1920, 1080)),
            occluding_rects: vec![Rect::from_xywh(1, 1, 10, 10)],
            target_focused: false,
            closed: false,
            ..HyprPlacementState::default()
        }));

        apply_hypr_placement_update("stable-1", &shared, None, vec![monitor()]);
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.window_rect, Some((10, 20, 300, 400)));
            assert!(!state.closed);
            assert_eq!(state.occluding_rects, vec![Rect::from_xywh(1, 1, 10, 10)]);
        }

        apply_hypr_placement_update(
            "stable-1",
            &shared,
            Some(b"not-valid-json"),
            vec![monitor()],
        );
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.window_rect, Some((10, 20, 300, 400)));
            assert!(!state.closed);
            assert_eq!(state.occluding_rects, vec![Rect::from_xywh(1, 1, 10, 10)]);
        }

        apply_hypr_placement_update(
            "stable-1",
            &shared,
            Some(br#"[{"address":"0xdead","at":[5,6],"size":[100,100],"monitor":0,"workspace":{"id":1},"mapped":true,"hidden":false,"stableId":"other"}]"#),
            vec![monitor()],
        );
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.window_rect, None);
            assert!(state.closed);
        }

        apply_hypr_placement_update(
            "stable-1",
            &shared,
            Some(br#"[{"address":"0xbeef","at":[12,34],"size":[640,480],"monitor":0,"workspace":{"id":1},"mapped":true,"hidden":false,"stableId":"stable-1"}]"#),
            vec![monitor()],
        );
        {
            let state = shared.lock().unwrap();
            assert_eq!(state.window_rect, Some((12, 34, 640, 480)));
            assert!(!state.closed);
        }
    }

    #[test]
    fn select_target_toplevel_follows_priority_order() {
        let entries = vec![
            entry("id-game", "steam_app_1113000", "Persona 4 Golden", false),
            entry("id-focused", "kitty", "Terminal", true),
            entry("id-profile", "steam_app_412830", "Steins;Gate", false),
        ];

        let explicit_id = select_target_toplevel(
            &entries,
            Some("id-game"),
            Some("id-focused"),
            &["id-profile".into()],
        )
        .unwrap();
        assert_eq!(explicit_id.identifier, "id-game");

        let explicit_app = select_target_toplevel(&entries, Some("KITTY"), None, &[]).unwrap();
        assert_eq!(explicit_app.identifier, "id-focused");

        let explicit_substring =
            select_target_toplevel(&entries, Some("persona"), None, &[]).unwrap();
        assert_eq!(explicit_substring.identifier, "id-game");

        let preferred = select_target_toplevel(
            &entries,
            None,
            Some("id-focused"),
            &["missing".into(), "id-profile".into()],
        )
        .unwrap();
        assert_eq!(preferred.identifier, "id-focused");

        let active = select_target_toplevel(&entries, None, Some("id-game"), &[]).unwrap();
        assert_eq!(active.identifier, "id-game");

        let focused = select_target_toplevel(&entries, None, Some("missing"), &[]).unwrap();
        assert_eq!(focused.identifier, "id-focused");

        let unfocused = vec![
            entry("id-first", "app", "First", false),
            entry("id-second", "app", "Second", false),
        ];
        let fallback = select_target_toplevel(&unfocused, None, None, &[]).unwrap();
        assert_eq!(fallback.identifier, "id-first");

        let err = select_target_toplevel(&entries, Some("no-such-window"), None, &[]).unwrap_err();
        assert!(err.contains("no-such-window"));
        assert!(err.contains("id-game"));
        assert!(err.contains("Persona 4 Golden"));
        assert!(select_target_toplevel(&[], None, None, &[]).is_err());
    }

    #[test]
    fn select_target_toplevel_prefers_active_focus_over_profile_fallback() {
        let entries = vec![
            entry("id-focused", "game_a", "Active Window", true),
            entry("id-profile", "game_b", "Profiled Window", false),
        ];
        let selected = select_target_toplevel(
            &entries,
            None,
            Some("id-focused"),
            &["id-profile".into()],
        )
        .unwrap();
        assert_eq!(selected.identifier, "id-focused");

        let focus_flag = select_target_toplevel(
            &entries,
            None,
            Some("missing"),
            &["id-profile".into()],
        )
        .unwrap();
        assert_eq!(focus_flag.identifier, "id-focused");

        let active_over_focused = vec![
            entry("id-other", "game_a", "Focused Flag", true),
            entry("id-active", "game_b", "Active Stable", false),
        ];
        let selected_active = select_target_toplevel(
            &active_over_focused,
            None,
            Some("id-active"),
            &["id-other".into()],
        )
        .unwrap();
        assert_eq!(selected_active.identifier, "id-active");

        let no_focus = vec![
            entry("id-first", "game_a", "First Window", false),
            entry("id-profile", "game_b", "Profiled Window", false),
        ];
        let fallback = select_target_toplevel(
            &no_focus,
            None,
            Some("missing"),
            &["missing".into(), "id-profile".into()],
        )
        .unwrap();
        assert_eq!(fallback.identifier, "id-profile");
    }

    #[test]
    fn finds_single_window_containing_region() {
        let monitors = vec![monitor()];
        let mut foreground = window("0xfg", Some("stable-fg"));
        foreground.x = 200;
        foreground.y = 100;
        foreground.width = 1200;
        foreground.height = 800;
        foreground.focus_history_id = 0;
        let mut background = window("0xbg", Some("stable-bg"));
        background.address = "0xbg".into();
        background.focus_history_id = 2;
        let mut other_ws = window("0xother", Some("stable-other"));
        other_ws.address = "0xother".into();
        other_ws.workspace_id = Some(2);
        other_ws.focus_history_id = 0;
        let mut no_stable = window("0xnoid", None);
        no_stable.address = "0xnoid".into();
        let clients = vec![background, foreground, other_ws, no_stable];

        let region = (300, 200, 600, 400);
        let (found, spec) =
            find_single_window_containing_rect(&clients, &monitors, region).unwrap();
        assert_eq!(found.address, "0xfg");
        assert!((spec.left - 100.0 / 1200.0).abs() < 1e-4);
        assert!((spec.top - 100.0 / 800.0).abs() < 1e-4);
        assert!((spec.right - 700.0 / 1200.0).abs() < 1e-4);
        assert!((spec.bottom - 500.0 / 800.0).abs() < 1e-4);

        let boundary = (200, 100, 960, 640);
        let (boundary_win, _) =
            find_single_window_containing_rect(&clients, &monitors, boundary).unwrap();
        assert_eq!(boundary_win.address, "0xfg");

        let mostly_outside = (200, 100, 1200, 1200);
        assert!(find_single_window_containing_rect(&clients, &monitors, mostly_outside).is_none());
        assert!(find_single_window_containing_rect(&clients, &monitors, (0, 0, 0, 10)).is_none());
    }

    #[test]
    fn derives_occlusion_rects_for_tracked_hypr_window() {
        let mut target = window("0xgame", Some("stable-game"));
        target.focus_history_id = 1;
        let mut overlay = window("0xterm", Some("stable-term"));
        overlay.address = "0xterm".into();
        overlay.x = 600;
        overlay.y = 300;
        overlay.width = 500;
        overlay.height = 400;
        overlay.floating = true;
        overlay.focus_history_id = 0;
        let clients = vec![target, overlay];
        let (rects, focused) =
            compute_hypr_occluding_rects(&clients, "0xgame", (0, 0), (1920, 1080));
        assert!(!focused);
        assert_eq!(
            rects,
            vec![Rect {
                left: 600,
                top: 300,
                right: 1100,
                bottom: 700,
            }]
        );
    }
}
