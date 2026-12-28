use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{
    self, ExtForeignToplevelListV1,
};
use wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{
    self, ExtImageCopyCaptureFrameV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{
    self, ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{
    self, ExtImageCopyCaptureSessionV1,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use waytrans_core::{
    CaptureEvent, CaptureTrust, Frame, Rect, RegionSpec, Result, ScreenCapture, WaytransError,
};

use crate::capture::{
    compute_hypr_occluding_rects, query_hypr_monitors_info, query_hypr_windows_info,
    CaptureOpenOptions, HyprMonitorInfo, HyprWindowInfo,
};
use crate::placement::{
    find_hypr_window_by_stable_id, hypr_active_window_stable_id, select_target_toplevel,
    HyprPlacementState, HyprPlacementTracker, ToplevelEntry,
};

fn capture_error(message: impl Into<String>) -> WaytransError {
    WaytransError::Capture(message.into())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaylandProtocolSupport {
    pub connected: bool,
    pub error: Option<String>,
    pub foreign_toplevel_list: bool,
    pub foreign_toplevel_image_capture_source_manager: bool,
    pub image_copy_capture_manager: bool,
    pub wl_shm: bool,
    pub wlr_foreign_toplevel_manager: bool,
}

impl WaylandProtocolSupport {
    pub fn from_global_interfaces<I, S>(interfaces: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut support = Self {
            connected: true,
            ..Self::default()
        };
        for interface in interfaces {
            match interface.as_ref() {
                "ext_foreign_toplevel_list_v1" => support.foreign_toplevel_list = true,
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    support.foreign_toplevel_image_capture_source_manager = true
                }
                "ext_image_copy_capture_manager_v1" => support.image_copy_capture_manager = true,
                "wl_shm" => support.wl_shm = true,
                "zwlr_foreign_toplevel_manager_v1" => {
                    support.wlr_foreign_toplevel_manager = true
                }
                _ => {}
            }
        }
        support
    }

    pub fn ext_copy_available(&self) -> bool {
        self.connected
            && self.foreign_toplevel_list
            && self.foreign_toplevel_image_capture_source_manager
            && self.image_copy_capture_manager
            && self.wl_shm
    }

    pub fn missing_ext_copy_protocols(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !self.foreign_toplevel_list {
            missing.push("ext_foreign_toplevel_list_v1");
        }
        if !self.foreign_toplevel_image_capture_source_manager {
            missing.push("ext_foreign_toplevel_image_capture_source_manager_v1");
        }
        if !self.image_copy_capture_manager {
            missing.push("ext_image_copy_capture_manager_v1");
        }
        if !self.wl_shm {
            missing.push("wl_shm");
        }
        missing
    }

    pub fn has_global(&self, interface: &str) -> bool {
        match interface {
            "ext_foreign_toplevel_list_v1" => self.foreign_toplevel_list,
            "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                self.foreign_toplevel_image_capture_source_manager
            }
            "ext_image_copy_capture_manager_v1" => self.image_copy_capture_manager,
            "wl_shm" => self.wl_shm,
            "zwlr_foreign_toplevel_manager_v1" => self.wlr_foreign_toplevel_manager,
            _ => false,
        }
    }
}

struct ProbeState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ProbeState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

pub fn probe_wayland_protocols() -> WaylandProtocolSupport {
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(err) => {
            return WaylandProtocolSupport {
                connected: false,
                error: Some(err.to_string()),
                ..WaylandProtocolSupport::default()
            };
        }
    };
    let globals = match registry_queue_init::<ProbeState>(&conn) {
        Ok((globals, _queue)) => globals,
        Err(err) => {
            return WaylandProtocolSupport {
                connected: false,
                error: Some(err.to_string()),
                ..WaylandProtocolSupport::default()
            };
        }
    };
    let names: Vec<String> = globals
        .contents()
        .clone_list()
        .into_iter()
        .map(|global| global.interface)
        .collect();
    WaylandProtocolSupport::from_global_interfaces(names)
}

#[derive(Debug, Clone, Default)]
struct ToplevelRecord {
    identifier: String,
    app_id: String,
    title: String,
    closed: bool,
}

#[derive(Default)]
struct ToplevelBook {
    handles: HashMap<ObjectId, ExtForeignToplevelHandleV1>,
    records: HashMap<ObjectId, ToplevelRecord>,
    order: Vec<ObjectId>,
}

impl ToplevelBook {
    fn on_toplevel(&mut self, handle: ExtForeignToplevelHandleV1) {
        let id = handle.id();
        if !self.records.contains_key(&id) {
            self.order.push(id.clone());
        }
        self.records.insert(id.clone(), ToplevelRecord::default());
        self.handles.insert(id, handle);
    }

    fn record_mut(&mut self, id: ObjectId) -> Option<&mut ToplevelRecord> {
        self.records.get_mut(&id)
    }

    fn ordered_records(&self) -> Vec<&ToplevelRecord> {
        self.order
            .iter()
            .filter_map(|id| self.records.get(id))
            .filter(|record| !record.closed && !record.identifier.is_empty())
            .collect()
    }

    fn handle_for_identifier(&self, identifier: &str) -> Option<ExtForeignToplevelHandleV1> {
        self.order.iter().find_map(|id| {
            let record = self.records.get(id)?;
            if record.closed || record.identifier != identifier {
                return None;
            }
            self.handles.get(id).cloned()
        })
    }

    fn destroy_all(&mut self) {
        for handle in self.handles.values() {
            handle.destroy();
        }
        self.handles.clear();
    }
}

fn append_book_event(
    book: &mut ToplevelBook,
    proxy: &ExtForeignToplevelHandleV1,
    event: ext_foreign_toplevel_handle_v1::Event,
) {
    match event {
        ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
            if let Some(record) = book.record_mut(proxy.id()) {
                record.identifier = identifier;
            }
        }
        ext_foreign_toplevel_handle_v1::Event::Title { title } => {
            if let Some(record) = book.record_mut(proxy.id()) {
                record.title = title;
            }
        }
        ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
            if let Some(record) = book.record_mut(proxy.id()) {
                record.app_id = app_id;
            }
        }
        ext_foreign_toplevel_handle_v1::Event::Done => {}
        ext_foreign_toplevel_handle_v1::Event::Closed => {
            if let Some(record) = book.record_mut(proxy.id()) {
                record.closed = true;
            }
        }
        _ => {}
    }
}

struct ListState {
    book: ToplevelBook,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ListState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for ListState {
    fn event(
        state: &mut Self,
        _proxy: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                state.book.on_toplevel(toplevel);
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {}
            _ => {}
        }
    }

    wayland_client::event_created_child!(ListState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for ListState {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        append_book_event(&mut state.book, proxy, event);
    }
}

#[derive(Default)]
struct WlrRecord {
    app_id: String,
    title: String,
    states: Vec<u32>,
    closed: bool,
}

#[derive(Default)]
struct WlrState {
    records: HashMap<ObjectId, WlrRecord>,
    order: Vec<ObjectId>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlrState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WlrState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            let id = toplevel.id();
            if !state.records.contains_key(&id) {
                state.order.push(id.clone());
            }
            state.records.insert(id, WlrRecord::default());
        }
    }

    wayland_client::event_created_child!(WlrState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WlrState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        let Some(record) = state.records.get_mut(&proxy.id()) else {
            return;
        };
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => record.title = title,
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => record.app_id = app_id,
            zwlr_foreign_toplevel_handle_v1::Event::State { state: bytes } => {
                record.states = bytes
                    .chunks_exact(4)
                    .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                    .collect();
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => record.closed = true,
            _ => {}
        }
    }
}

fn query_wlr_active_toplevel() -> Option<(String, String)> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<WlrState>(&conn).ok()?;
    let qh = queue.handle();
    let manager = globals
        .bind::<ZwlrForeignToplevelManagerV1, _, _>(&qh, 1..=3, ())
        .ok()?;
    let mut state = WlrState::default();
    let _ = queue.roundtrip(&mut state);
    let _ = queue.roundtrip(&mut state);
    let picked = state
        .order
        .iter()
        .filter_map(|id| state.records.get(id))
        .find(|record| !record.closed && record.states.contains(&2))
        .or_else(|| {
            state
                .order
                .iter()
                .filter_map(|id| state.records.get(id))
                .find(|record| !record.closed)
        })
        .map(|record| (record.title.clone(), record.app_id.clone()));
    manager.stop();
    let _ = conn.flush();
    picked
}

fn build_toplevel_entries(
    book: &ToplevelBook,
    clients: &[HyprWindowInfo],
    monitors: &[HyprMonitorInfo],
    active_stable_id: Option<&str>,
    wlr_active: Option<&(String, String)>,
) -> Vec<ToplevelEntry> {
    let mut entries: Vec<ToplevelEntry> = book
        .ordered_records()
        .into_iter()
        .map(|record| {
            let client = find_hypr_window_by_stable_id(clients, &record.identifier);
            let geometry = client.map(|c| (c.x, c.y, c.width, c.height));
            let monitor_name = client.and_then(|c| {
                monitors
                    .iter()
                    .find(|m| m.id == c.monitor_id)
                    .and_then(|m| m.name.clone())
            });
            let hypr_address = client.map(|c| c.address.clone());
            let fullscreen = client.map(|c| c.fullscreen > 0).unwrap_or(false);
            let mut focused = client
                .map(|c| c.focus_history_id == 0)
                .unwrap_or(false)
                || active_stable_id == Some(record.identifier.as_str());
            if !focused {
                if let Some((title, app_id)) = wlr_active {
                    let app_match = !app_id.is_empty()
                        && (record.app_id.eq_ignore_ascii_case(app_id)
                            || app_id.eq_ignore_ascii_case(&record.app_id));
                    let title_match = !title.is_empty() && record.title == *title;
                    if app_match && title_match {
                        focused = true;
                    } else if app_match && record.title.is_empty() {
                        focused = true;
                    }
                }
            }
            ToplevelEntry {
                identifier: record.identifier.clone(),
                app_id: record.app_id.clone(),
                title: record.title.clone(),
                hypr_address,
                geometry,
                monitor_name,
                focused,
                fullscreen,
            }
        })
        .collect();
    if !entries.iter().any(|entry| entry.focused) {
        if let Some((title, app_id)) = wlr_active {
            if let Some(entry) = entries.iter_mut().find(|entry| {
                !entry.app_id.is_empty()
                    && entry.app_id.eq_ignore_ascii_case(app_id)
                    && (entry.title.is_empty() || title.is_empty() || entry.title == *title)
            }) {
                entry.focused = true;
            }
        }
    }
    entries
}

pub fn list_ext_toplevels() -> Result<Vec<ToplevelEntry>> {
    let conn = Connection::connect_to_env()
        .map_err(|err| capture_error(format!("Failed to connect to Wayland compositor: {err}")))?;
    let (globals, mut queue) = registry_queue_init::<ListState>(&conn)
        .map_err(|err| capture_error(format!("Failed to initialize Wayland registry: {err}")))?;
    let qh = queue.handle();
    let list = globals
        .bind::<ExtForeignToplevelListV1, _, _>(&qh, 1..=1, ())
        .map_err(|err| {
            capture_error(format!(
                "Compositor does not advertise ext_foreign_toplevel_list_v1: {err}"
            ))
        })?;
    let mut state = ListState {
        book: ToplevelBook::default(),
    };
    queue
        .roundtrip(&mut state)
        .map_err(|err| capture_error(format!("Failed to enumerate toplevels: {err}")))?;
    let _ = queue.roundtrip(&mut state);
    let clients = query_hypr_windows_info();
    let monitors = query_hypr_monitors_info();
    let active_stable = hypr_active_window_stable_id();
    let wlr_active = if active_stable.is_none() || clients.is_empty() {
        query_wlr_active_toplevel()
    } else {
        None
    };
    let entries = build_toplevel_entries(
        &state.book,
        &clients,
        &monitors,
        active_stable.as_deref(),
        wlr_active.as_ref(),
    );
    list.stop();
    state.book.destroy_all();
    list.destroy();
    let _ = conn.flush();
    let _ = queue.roundtrip(&mut state);
    Ok(entries)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureConstraints {
    width: u32,
    height: u32,
    formats: Vec<wl_shm::Format>,
}

impl CaptureConstraints {
    fn preferred_format(&self) -> Option<wl_shm::Format> {
        const PREFERRED: [wl_shm::Format; 6] = [
            wl_shm::Format::Xrgb8888,
            wl_shm::Format::Argb8888,
            wl_shm::Format::Xbgr8888,
            wl_shm::Format::Abgr8888,
            wl_shm::Format::Rgb888,
            wl_shm::Format::Bgr888,
        ];
        PREFERRED
            .iter()
            .copied()
            .find(|format| self.formats.contains(format))
    }
}

#[derive(Debug, Default)]
struct PendingConstraints {
    width: Option<u32>,
    height: Option<u32>,
    formats: Vec<wl_shm::Format>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameFailure {
    Unknown,
    BufferConstraints,
    Stopped,
}

struct CaptureState {
    shm: Option<wl_shm::WlShm>,
    source_manager: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    capture_manager: Option<ExtImageCopyCaptureManagerV1>,
    list: Option<ExtForeignToplevelListV1>,
    toplevels: ToplevelBook,
    source: Option<ExtImageCaptureSourceV1>,
    session: Option<ExtImageCopyCaptureSessionV1>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    target_handle_id: Option<ObjectId>,
    pending_constraints: PendingConstraints,
    constraints: Option<CaptureConstraints>,
    constraints_dirty: bool,
    awaiting_constraints_update: bool,
    constraints_wait_since: Option<Instant>,
    buffer_constraint_failures: u32,
    buffer_damaged_initial: bool,
    session_stopped: bool,
    target_closed: bool,
    list_finished: bool,
    frame_transform: wl_output::Transform,
    frame_ready: bool,
    frame_failed: Option<FrameFailure>,
    buffer: Option<ShmBuffer>,
}

impl CaptureState {
    fn new() -> Self {
        Self {
            shm: None,
            source_manager: None,
            capture_manager: None,
            list: None,
            toplevels: ToplevelBook::default(),
            source: None,
            session: None,
            frame: None,
            target_handle_id: None,
            pending_constraints: PendingConstraints::default(),
            constraints: None,
            constraints_dirty: false,
            awaiting_constraints_update: false,
            constraints_wait_since: None,
            buffer_constraint_failures: 0,
            buffer_damaged_initial: false,
            session_stopped: false,
            target_closed: false,
            list_finished: false,
            frame_transform: wl_output::Transform::Normal,
            frame_ready: false,
            frame_failed: None,
            buffer: None,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                state.toplevels.on_toplevel(toplevel);
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                state.list_finished = true;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(CaptureState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        let is_target = state.target_handle_id.as_ref() == Some(&proxy.id());
        if is_target && matches!(event, ext_foreign_toplevel_handle_v1::Event::Closed) {
            state.target_closed = true;
        }
        append_book_event(&mut state.toplevels, proxy, event);
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtForeignToplevelImageCaptureSourceManagerV1,
        _event: wayland_protocols::ext::image_capture_source::v1::client::ext_foreign_toplevel_image_capture_source_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtImageCopyCaptureManagerV1,
        _event: ext_image_copy_capture_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCaptureSourceV1, ()> for CaptureState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtImageCaptureSourceV1,
        _event: wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.pending_constraints.width = Some(width);
                state.pending_constraints.height = Some(height);
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                if let WEnum::Value(format) = format {
                    if !state.pending_constraints.formats.contains(&format) {
                        state.pending_constraints.formats.push(format);
                    }
                }
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                let width = state.pending_constraints.width.take();
                let height = state.pending_constraints.height.take();
                let formats = std::mem::take(&mut state.pending_constraints.formats);
                if let (Some(width), Some(height)) = (width, height) {
                    if width > 0 && height > 0 {
                        let next = CaptureConstraints {
                            width,
                            height,
                            formats,
                        };
                        if state.constraints.as_ref() != Some(&next) {
                            state.constraints = Some(next);
                            state.constraints_dirty = true;
                            state.buffer_constraint_failures = 0;
                        }
                        state.awaiting_constraints_update = false;
                        state.constraints_wait_since = None;
                    }
                }
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                state.session_stopped = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for CaptureState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform { transform } => {
                if let WEnum::Value(transform) = transform {
                    state.frame_transform = transform;
                }
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                state.frame_ready = true;
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                state.frame_failed = Some(match reason {
                    WEnum::Value(ext_image_copy_capture_frame_v1::FailureReason::BufferConstraints) => {
                        FrameFailure::BufferConstraints
                    }
                    WEnum::Value(ext_image_copy_capture_frame_v1::FailureReason::Stopped) => {
                        FrameFailure::Stopped
                    }
                    _ => FrameFailure::Unknown,
                });
            }
            _ => {}
        }
    }
}

fn format_bytes_per_pixel(format: wl_shm::Format) -> Result<usize> {
    match format {
        wl_shm::Format::Argb8888
        | wl_shm::Format::Xrgb8888
        | wl_shm::Format::Abgr8888
        | wl_shm::Format::Xbgr8888 => Ok(4),
        wl_shm::Format::Rgb888 | wl_shm::Format::Bgr888 => Ok(3),
        other => Err(capture_error(format!(
            "Unsupported wl_shm capture format: {other:?}"
        ))),
    }
}

struct ShmMapping {
    fd: OwnedFd,
    ptr: *mut c_void,
    len: usize,
}

unsafe impl Send for ShmMapping {}

impl ShmMapping {
    fn new(len: usize) -> Result<Self> {
        let name = CString::new("waytrans-ext-copy").expect("static name has no nul");
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(capture_error(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) };
        if rc != 0 {
            return Err(capture_error(format!(
                "ftruncate failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(capture_error(format!(
                "mmap failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self { fd, ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

struct ShmBuffer {
    mapping: ShmMapping,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    stride: usize,
    format: wl_shm::Format,
}

impl ShmBuffer {
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<CaptureState>,
        width: u32,
        height: u32,
        format: wl_shm::Format,
    ) -> Result<Self> {
        let bpp = format_bytes_per_pixel(format)?;
        let stride = (width as usize)
            .checked_mul(bpp)
            .ok_or_else(|| capture_error("Capture stride overflow"))?;
        let len = stride
            .checked_mul(height as usize)
            .ok_or_else(|| capture_error("Capture buffer size overflow"))?;
        let mapping = ShmMapping::new(len)?;
        let pool = shm.create_pool(mapping.fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            mapping,
            pool,
            buffer,
            width,
            height,
            stride,
            format,
        })
    }

    fn bytes(&self) -> &[u8] {
        self.mapping.as_slice()
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

fn oriented_dimensions(width: u32, height: u32, transform: wl_output::Transform) -> (u32, u32) {
    match transform {
        wl_output::Transform::_90
        | wl_output::Transform::_270
        | wl_output::Transform::Flipped90
        | wl_output::Transform::Flipped270 => (height, width),
        _ => (width, height),
    }
}

fn oriented_to_buffer(
    ox: u32,
    oy: u32,
    width: u32,
    height: u32,
    transform: wl_output::Transform,
) -> (u32, u32) {
    match transform {
        wl_output::Transform::_90 => (width - 1 - oy, ox),
        wl_output::Transform::_180 => (width - 1 - ox, height - 1 - oy),
        wl_output::Transform::_270 => (oy, height - 1 - ox),
        wl_output::Transform::Flipped => (width - 1 - ox, oy),
        wl_output::Transform::Flipped90 => (oy, ox),
        wl_output::Transform::Flipped180 => (ox, height - 1 - oy),
        wl_output::Transform::Flipped270 => (width - 1 - oy, height - 1 - ox),
        _ => (ox, oy),
    }
}

fn decode_pixel(data: &[u8], offset: usize, format: wl_shm::Format) -> Result<[u8; 3]> {
    match format {
        wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => {
            if offset + 3 >= data.len() {
                return Err(capture_error("Truncated shm capture pixel"));
            }
            Ok([data[offset + 2], data[offset + 1], data[offset]])
        }
        wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
            if offset + 3 >= data.len() {
                return Err(capture_error("Truncated shm capture pixel"));
            }
            Ok([data[offset], data[offset + 1], data[offset + 2]])
        }
        wl_shm::Format::Rgb888 => {
            if offset + 2 >= data.len() {
                return Err(capture_error("Truncated shm capture pixel"));
            }
            Ok([data[offset + 2], data[offset + 1], data[offset]])
        }
        wl_shm::Format::Bgr888 => {
            if offset + 2 >= data.len() {
                return Err(capture_error("Truncated shm capture pixel"));
            }
            Ok([data[offset], data[offset + 1], data[offset + 2]])
        }
        other => Err(capture_error(format!(
            "Unsupported wl_shm capture format: {other:?}"
        ))),
    }
}

pub fn convert_shm_to_rgb24(
    data: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    format: wl_shm::Format,
    transform: wl_output::Transform,
    region: RegionSpec,
    target_size: Option<(u32, u32)>,
) -> Result<Frame> {
    convert_shm_to_rgb24_impl(
        data,
        stride,
        width,
        height,
        format,
        transform,
        region,
        target_size,
        true,
    )
}

fn convert_shm_to_rgb24_impl(
    data: &[u8],
    stride: usize,
    width: u32,
    height: u32,
    format: wl_shm::Format,
    transform: wl_output::Transform,
    region: RegionSpec,
    target_size: Option<(u32, u32)>,
    use_fast_path: bool,
) -> Result<Frame> {
    if width == 0 || height == 0 {
        return Err(capture_error("Capture frame has zero dimensions"));
    }
    let bpp = format_bytes_per_pixel(format)?;
    let min_stride = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| capture_error("Capture row stride overflow"))?;
    let stride = if stride == 0 { min_stride } else { stride };
    if stride < min_stride {
        return Err(capture_error(format!(
            "Capture stride {stride} is smaller than minimum row size {min_stride}"
        )));
    }
    let required = stride
        .checked_mul(height as usize)
        .ok_or_else(|| capture_error("Capture buffer size overflow"))?;
    if data.len() < required {
        return Err(capture_error(format!(
            "Truncated shm capture buffer: got {} bytes, need {required}",
            data.len()
        )));
    }
    let (oriented_w, oriented_h) = oriented_dimensions(width, height, transform);
    let (crop_x, crop_y, crop_w, crop_h) = region.to_pixel_crop(oriented_w, oriented_h);
    let (out_w, out_h) = match target_size {
        Some((tw, th)) if tw > 0 && th > 0 => (tw, th),
        _ => (crop_w, crop_h),
    };
    let capacity = (out_w as usize) * (out_h as usize) * 3;
    if use_fast_path
        && matches!(transform, wl_output::Transform::Normal)
        && out_w == crop_w
        && out_h == crop_h
    {
        let mut rgb = Vec::with_capacity(capacity);
        match format {
            wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888 => {
                for y in crop_y..crop_y + crop_h {
                    let row_start = (y as usize) * stride + (crop_x as usize) * 4;
                    let row_end = row_start + (crop_w as usize) * 4;
                    for px in data[row_start..row_end].chunks_exact(4) {
                        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                    }
                }
            }
            wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888 => {
                for y in crop_y..crop_y + crop_h {
                    let row_start = (y as usize) * stride + (crop_x as usize) * 4;
                    let row_end = row_start + (crop_w as usize) * 4;
                    for px in data[row_start..row_end].chunks_exact(4) {
                        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
                    }
                }
            }
            wl_shm::Format::Rgb888 => {
                for y in crop_y..crop_y + crop_h {
                    let row_start = (y as usize) * stride + (crop_x as usize) * 3;
                    let row_end = row_start + (crop_w as usize) * 3;
                    for px in data[row_start..row_end].chunks_exact(3) {
                        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
                    }
                }
            }
            wl_shm::Format::Bgr888 => {
                for y in crop_y..crop_y + crop_h {
                    let row_start = (y as usize) * stride + (crop_x as usize) * 3;
                    let row_end = row_start + (crop_w as usize) * 3;
                    for px in data[row_start..row_end].chunks_exact(3) {
                        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
                    }
                }
            }
            _ => {}
        }
        return Ok(Frame::new(out_w, out_h, rgb));
    }
    let mut rgb = vec![0u8; capacity];
    let mut dst = 0usize;
    for oy in 0..out_h {
        let sy = crop_y + ((oy as u64 * crop_h as u64) / out_h as u64) as u32;
        for ox in 0..out_w {
            let sx = crop_x + ((ox as u64 * crop_w as u64) / out_w as u64) as u32;
            let (bx, by) = oriented_to_buffer(sx, sy, width, height, transform);
            let offset = (by as usize) * stride + (bx as usize) * bpp;
            let pixel = decode_pixel(data, offset, format)?;
            rgb[dst] = pixel[0];
            rgb[dst + 1] = pixel[1];
            rgb[dst + 2] = pixel[2];
            dst += 3;
        }
    }
    Ok(Frame::new(out_w, out_h, rgb))
}

struct MailboxState {
    latest: Option<Frame>,
    latest_seq: u64,
    events: Vec<CaptureEvent>,
    error: Option<String>,
}

struct ExtMailbox {
    state: Mutex<MailboxState>,
    ready: Condvar,
    fresh_requested: AtomicBool,
    wake_fd: Option<OwnedFd>,
}

fn create_wake_fd() -> Option<OwnedFd> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

impl ExtMailbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(MailboxState {
                latest: None,
                latest_seq: 0,
                events: Vec::new(),
                error: None,
            }),
            ready: Condvar::new(),
            fresh_requested: AtomicBool::new(false),
            wake_fd: create_wake_fd(),
        }
    }

    fn request_fresh_capture(&self) {
        self.fresh_requested.store(true, Ordering::Release);
        if let Some(fd) = self.wake_fd.as_ref() {
            let value: u64 = 1;
            unsafe {
                let _ = libc::write(
                    fd.as_raw_fd(),
                    &value as *const u64 as *const libc::c_void,
                    std::mem::size_of::<u64>(),
                );
            }
        }
    }

    fn take_fresh_request(&self) -> bool {
        if let Some(fd) = self.wake_fd.as_ref() {
            let mut value: u64 = 0;
            loop {
                let n = unsafe {
                    libc::read(
                        fd.as_raw_fd(),
                        &mut value as *mut u64 as *mut libc::c_void,
                        std::mem::size_of::<u64>(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }
        }
        self.fresh_requested.swap(false, Ordering::AcqRel)
    }

    fn wake_fd(&self) -> Option<RawFd> {
        self.wake_fd.as_ref().map(|fd| fd.as_raw_fd())
    }

    fn latest_seq(&self) -> u64 {
        self.state.lock().unwrap().latest_seq
    }

    fn publish_frame(&self, frame: Frame) {
        let mut guard = self.state.lock().unwrap();
        guard.latest = Some(frame);
        guard.latest_seq += 1;
        self.ready.notify_all();
    }

    fn publish_event(&self, event: CaptureEvent) {
        let mut guard = self.state.lock().unwrap();
        guard.events.push(event);
    }

    fn publish_lost(&self, reason: impl Into<String>) {
        let reason = reason.into();
        let mut guard = self.state.lock().unwrap();
        guard.events.push(CaptureEvent::Lost(reason.clone()));
        guard.error = Some(reason);
        self.ready.notify_all();
    }

    fn publish_error(&self, reason: impl Into<String>) {
        let reason = reason.into();
        let mut guard = self.state.lock().unwrap();
        guard.error = Some(reason);
        self.ready.notify_all();
    }

    fn capture_wait(&self, timeout: Duration) -> Result<Frame> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap();
        loop {
            if let Some(err) = guard.error.clone() {
                return Err(capture_error(err));
            }
            if let Some(frame) = guard.latest.clone() {
                return Ok(frame);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(capture_error("No ext-copy frame has arrived yet"));
            }
            let (next, _) = self
                .ready
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = next;
        }
    }

    fn capture_fresh_wait(&self, timeout: Duration) -> Result<Frame> {
        let start_seq = self.state.lock().unwrap().latest_seq;
        self.request_fresh_capture();
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap();
        loop {
            if let Some(err) = guard.error.clone() {
                return Err(capture_error(err));
            }
            if guard.latest_seq > start_seq {
                if let Some(frame) = guard.latest.clone() {
                    return Ok(frame);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                if let Some(frame) = guard.latest.clone() {
                    return Ok(frame);
                }
                return Err(capture_error("No ext-copy frame has arrived yet"));
            }
            let (next, _) = self
                .ready
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = next;
        }
    }

    fn drain_events(&self) -> Vec<CaptureEvent> {
        std::mem::take(&mut self.state.lock().unwrap().events)
    }
}

fn window_target_size(
    placement: &Arc<Mutex<HyprPlacementState>>,
    fallback_window: Option<(i32, i32, u32, u32)>,
    region: RegionSpec,
) -> Option<(u32, u32)> {
    let window = {
        let state = placement.lock().unwrap();
        state.window_rect.or(fallback_window)
    }
    .filter(|(_, _, w, h)| *w > 0 && *h > 0)?;
    let (_, _, w, h) = region.to_logical_rect(0, 0, window.2, window.3);
    Some((w.max(1), h.max(1)))
}

const MIN_CAPTURE_INTERVAL: Duration = Duration::from_millis(33);
const CONSTRAINTS_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_BUFFER_CONSTRAINT_FAILURES: u32 = 5;

fn worker_loop(
    conn: Connection,
    mut queue: EventQueue<CaptureState>,
    mut state: CaptureState,
    placement: Arc<Mutex<HyprPlacementState>>,
    region: RegionSpec,
    fallback_window: Option<(i32, i32, u32, u32)>,
    mailbox: Arc<ExtMailbox>,
    stop: Arc<AtomicBool>,
) {
    let qh = queue.handle();
    let mut last_capture_at: Option<Instant> = None;
    let mut fresh_pending = false;
    while !stop.load(Ordering::Relaxed) {
        if let Err(err) = queue.dispatch_pending(&mut state) {
            mailbox.publish_error(format!("Wayland dispatch failed: {err}"));
            break;
        }
        if state.session_stopped {
            mailbox.publish_lost("ext-copy capture session stopped");
            break;
        }
        if state.target_closed {
            mailbox.publish_lost("Captured window was closed");
            break;
        }
        if state.list_finished {
            mailbox.publish_lost("Compositor closed the toplevel list");
            break;
        }
        if placement.lock().unwrap().closed {
            mailbox.publish_lost("Captured window was closed");
            break;
        }
        if mailbox.take_fresh_request() {
            fresh_pending = true;
        }
        if state.awaiting_constraints_update {
            let timed_out = state
                .constraints_wait_since
                .map(|since| since.elapsed() >= CONSTRAINTS_WAIT_TIMEOUT)
                .unwrap_or(false);
            if timed_out {
                state.awaiting_constraints_update = false;
                state.constraints_wait_since = None;
            }
        }

        if state.constraints_dirty {
            state.constraints_dirty = false;
            let Some(constraints) = state.constraints.clone() else {
                continue;
            };
            let Some(format) = constraints.preferred_format() else {
                mailbox.publish_error(format!(
                    "Compositor advertised no supported wl_shm format for capture {:?}",
                    constraints.formats
                ));
                break;
            };
            let needs_realloc = state
                .buffer
                .as_ref()
                .map(|buffer| {
                    buffer.width != constraints.width
                        || buffer.height != constraints.height
                        || buffer.format != format
                })
                .unwrap_or(true);
            if needs_realloc {
                if let Some(frame) = state.frame.take() {
                    frame.destroy();
                }
                state.frame_ready = false;
                state.frame_failed = None;
                state.frame_transform = wl_output::Transform::Normal;
                state.buffer = None;
                let Some(shm) = state.shm.as_ref() else {
                    mailbox.publish_error("wl_shm global is unavailable");
                    break;
                };
                match ShmBuffer::new(
                    shm,
                    &qh,
                    constraints.width,
                    constraints.height,
                    format,
                ) {
                    Ok(buffer) => {
                        state.buffer = Some(buffer);
                        state.buffer_damaged_initial = true;
                    }
                    Err(err) => {
                        mailbox.publish_error(err.to_string());
                        break;
                    }
                }
                let (_, _, scan_w, scan_h) = window_target_size(
                    &placement,
                    fallback_window,
                    region,
                )
                .map(|(w, h)| (0, 0, w, h))
                .unwrap_or((0, 0, constraints.width, constraints.height));
                mailbox.publish_event(CaptureEvent::Resized {
                    width: scan_w,
                    height: scan_h,
                });
            }
        }

        if state.frame_ready {
            if let (Some(buffer), Some(constraints)) =
                (state.buffer.as_ref(), state.constraints.as_ref())
            {
                let transform = state.frame_transform;
                let target = window_target_size(&placement, fallback_window, region);
                match convert_shm_to_rgb24(
                    buffer.bytes(),
                    buffer.stride,
                    buffer.width,
                    buffer.height,
                    buffer.format,
                    transform,
                    region,
                    target,
                ) {
                    Ok(frame) => {
                        state.buffer_constraint_failures = 0;
                        mailbox.publish_frame(frame);
                    }
                    Err(err) => {
                        mailbox.publish_error(err.to_string());
                        if let Some(frame) = state.frame.take() {
                            frame.destroy();
                        }
                        break;
                    }
                }
                if state.constraints.as_ref() == Some(constraints) {
                    if let Some(frame) = state.frame.take() {
                        frame.destroy();
                    }
                    state.frame_ready = false;
                    state.frame_failed = None;
                    state.frame_transform = wl_output::Transform::Normal;
                }
            } else {
                if let Some(frame) = state.frame.take() {
                    frame.destroy();
                }
                state.frame_ready = false;
            }
        }

        if let Some(reason) = state.frame_failed.take() {
            if let Some(frame) = state.frame.take() {
                frame.destroy();
            }
            state.frame_ready = false;
            state.frame_transform = wl_output::Transform::Normal;
            match reason {
                FrameFailure::BufferConstraints => {
                    state.buffer_constraint_failures =
                        state.buffer_constraint_failures.saturating_add(1);
                    if state.buffer_constraint_failures >= MAX_BUFFER_CONSTRAINT_FAILURES {
                        mailbox.publish_error(
                            "ext-copy capture failed repeatedly due to buffer constraints",
                        );
                        break;
                    }
                    let buffer_matches_current = match (state.buffer.as_ref(), state.constraints.as_ref()) {
                        (Some(buffer), Some(constraints)) => {
                            buffer.width == constraints.width
                                && buffer.height == constraints.height
                                && Some(buffer.format) == constraints.preferred_format()
                        }
                        _ => false,
                    };
                    if buffer_matches_current {
                        state.awaiting_constraints_update = true;
                        state.constraints_wait_since = Some(Instant::now());
                    } else {
                        state.constraints_dirty = true;
                        state.awaiting_constraints_update = false;
                        state.constraints_wait_since = None;
                    }
                }
                FrameFailure::Stopped => {
                    mailbox.publish_lost("ext-copy frame failed because session stopped");
                    break;
                }
                FrameFailure::Unknown => {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }

        let now = Instant::now();
        if state.frame.is_none() && !state.session_stopped && !state.awaiting_constraints_update {
            let can_capture = match (
                state.buffer.as_ref(),
                state.session.as_ref(),
                state.constraints.as_ref(),
            ) {
                (Some(buffer), Some(_), Some(constraints)) => {
                    buffer.width == constraints.width
                        && buffer.height == constraints.height
                        && Some(buffer.format) == constraints.preferred_format()
                }
                _ => false,
            };
            let pacing_ready = last_capture_at
                .map(|last| now.duration_since(last) >= MIN_CAPTURE_INTERVAL)
                .unwrap_or(true);
            if can_capture && (fresh_pending || pacing_ready) {
                let session = state.session.as_ref().unwrap();
                let buffer = state.buffer.as_ref().unwrap();
                let frame = session.create_frame(&qh, ());
                frame.attach_buffer(&buffer.buffer);
                if state.buffer_damaged_initial {
                    frame.damage_buffer(
                        0,
                        0,
                        buffer.width as i32,
                        buffer.height as i32,
                    );
                    state.buffer_damaged_initial = false;
                }
                frame.capture();
                state.frame = Some(frame);
                state.frame_ready = false;
                state.frame_failed = None;
                state.frame_transform = wl_output::Transform::Normal;
                last_capture_at = Some(now);
                fresh_pending = false;
            }
        }

        let _ = conn.flush();
        let mut poll_timeout_ms = 8i32;
        if state.frame.is_none()
            && state.buffer.is_some()
            && !state.awaiting_constraints_update
            && !fresh_pending
        {
            if let Some(last) = last_capture_at {
                let remaining = MIN_CAPTURE_INTERVAL.saturating_sub(last.elapsed());
                poll_timeout_ms = remaining.as_millis().max(1).min(33) as i32;
            } else {
                poll_timeout_ms = 1;
            }
        }
        let mut connection_lost = false;
        if let Some(guard) = conn.prepare_read() {
            let fd = guard.connection_fd().as_raw_fd();
            let wake_fd = mailbox.wake_fd();
            let mut pfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd.unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if wake_fd.is_some() { 2 } else { 1 };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, poll_timeout_ms) };
            if rc > 0 {
                let conn_events = pfds[0].revents;
                if conn_events & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    connection_lost = true;
                } else if conn_events & libc::POLLIN != 0 {
                    let _ = guard.read();
                }
            }
        } else {
            thread::sleep(Duration::from_millis(1));
        }
        if connection_lost {
            mailbox.publish_lost("Wayland connection closed");
            break;
        }
    }

    if let Some(frame) = state.frame.take() {
        frame.destroy();
    }
    if let Some(session) = state.session.take() {
        session.destroy();
    }
    if let Some(source) = state.source.take() {
        source.destroy();
    }
    if let Some(list) = state.list.take() {
        list.stop();
        list.destroy();
    }
    state.toplevels.destroy_all();
    if let Some(manager) = state.capture_manager.take() {
        manager.destroy();
    }
    if let Some(manager) = state.source_manager.take() {
        manager.destroy();
    }
    let _ = conn.flush();
}

fn initial_placement_state(
    selected: &ToplevelEntry,
    fallback_monitor: (i32, i32, u32, u32),
) -> HyprPlacementState {
    let clients = query_hypr_windows_info();
    let monitors = query_hypr_monitors_info();
    let mut state = HyprPlacementState::default();
    state.clients = clients.clone();
    state.monitors = monitors.clone();
    let client = selected
        .hypr_address
        .as_deref()
        .and_then(|address| clients.iter().find(|client| client.address == address));
    let monitor = client.and_then(|client| {
        monitors
            .iter()
            .find(|monitor| monitor.id == client.monitor_id)
    });
    let monitor_rect = monitor
        .map(|monitor| {
            (
                monitor.x,
                monitor.y,
                monitor.logical_width,
                monitor.logical_height,
            )
        })
        .or_else(|| {
            selected.monitor_name.as_deref().and_then(|name| {
                monitors
                    .iter()
                    .find(|monitor| monitor.name.as_deref() == Some(name))
                    .map(|monitor| {
                        (
                            monitor.x,
                            monitor.y,
                            monitor.logical_width,
                            monitor.logical_height,
                        )
                    })
            })
        })
        .unwrap_or(fallback_monitor);
    state.monitor_rect = Some(monitor_rect);
    state.monitor_name = monitor
        .and_then(|monitor| monitor.name.clone())
        .or_else(|| selected.monitor_name.clone());
    if let Some(client) = client {
        state.window_rect = Some((client.x, client.y, client.width, client.height));
        let (rects, focused) = compute_hypr_occluding_rects(
            &clients,
            &client.address,
            (monitor_rect.0, monitor_rect.1),
            (monitor_rect.2, monitor_rect.3),
        );
        state.occluding_rects = rects;
        state.target_focused = focused;
    } else {
        state.window_rect = selected.geometry;
        state.target_focused = selected.focused;
    }
    state
}

pub struct ExtToplevelCapture {
    mailbox: Arc<ExtMailbox>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    placement: Arc<Mutex<HyprPlacementState>>,
    _tracker: Option<HyprPlacementTracker>,
    fallback_window: Option<(i32, i32, u32, u32)>,
    fallback_monitor: (i32, i32, u32, u32),
    fallback_monitor_name: Option<String>,
    region: RegionSpec,
    target_identifier: String,
    target_title: String,
    target_app_id: String,
}

impl ExtToplevelCapture {
    pub fn open(
        options: &CaptureOpenOptions,
        fallback_monitor: (i32, i32, u32, u32),
    ) -> Result<Self> {
        let fallback_monitor = if fallback_monitor.2 > 0 && fallback_monitor.3 > 0 {
            fallback_monitor
        } else {
            (fallback_monitor.0, fallback_monitor.1, 1920, 1080)
        };
        let conn = Connection::connect_to_env()
            .map_err(|err| capture_error(format!("Failed to connect to Wayland compositor: {err}")))?;
        let (globals, mut queue) = registry_queue_init::<CaptureState>(&conn)
            .map_err(|err| capture_error(format!("Failed to initialize Wayland registry: {err}")))?;
        let qh = queue.handle();
        let list = globals
            .bind::<ExtForeignToplevelListV1, _, _>(&qh, 1..=1, ())
            .map_err(|err| {
                capture_error(format!(
                    "Compositor does not advertise ext_foreign_toplevel_list_v1: {err}"
                ))
            })?;
        let source_manager = globals
            .bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|err| {
                capture_error(format!(
                    "Compositor does not advertise ext_foreign_toplevel_image_capture_source_manager_v1: {err}"
                ))
            })?;
        let capture_manager = globals
            .bind::<ExtImageCopyCaptureManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|err| {
                capture_error(format!(
                    "Compositor does not advertise ext_image_copy_capture_manager_v1: {err}"
                ))
            })?;
        let shm = globals
            .bind::<wl_shm::WlShm, _, _>(&qh, 1..=1, ())
            .map_err(|err| capture_error(format!("Compositor does not advertise wl_shm: {err}")))?;
        let mut state = CaptureState::new();
        state.list = Some(list.clone());
        state.source_manager = Some(source_manager);
        state.capture_manager = Some(capture_manager);
        state.shm = Some(shm);
        queue
            .roundtrip(&mut state)
            .map_err(|err| capture_error(format!("Failed to enumerate toplevels: {err}")))?;
        let _ = queue.roundtrip(&mut state);
        let clients = query_hypr_windows_info();
        let monitors = query_hypr_monitors_info();
        let active_stable = hypr_active_window_stable_id();
        let wlr_active =
            if active_stable.is_none() || clients.is_empty() {
                query_wlr_active_toplevel()
            } else {
                None
            };
        let entries = build_toplevel_entries(
            &state.toplevels,
            &clients,
            &monitors,
            active_stable.as_deref(),
            wlr_active.as_ref(),
        );
        let selected = select_target_toplevel(
            &entries,
            options.window_selector.as_deref(),
            active_stable.as_deref(),
            &options.preferred_window_identifiers,
        )
        .map_err(capture_error)?
        .clone();
        let handle = state
            .toplevels
            .handle_for_identifier(&selected.identifier)
            .ok_or_else(|| capture_error("Selected toplevel is no longer available"))?;
        state.target_handle_id = Some(handle.id());
        let source = state
            .source_manager
            .as_ref()
            .unwrap()
            .create_source(&handle, &qh, ());
        state.source = Some(source.clone());
        let session = state
            .capture_manager
            .as_ref()
            .unwrap()
            .create_session(
                &source,
                ext_image_copy_capture_manager_v1::Options::empty(),
                &qh,
                (),
            );
        state.session = Some(session);
        for _ in 0..4 {
            queue
                .roundtrip(&mut state)
                .map_err(|err| capture_error(format!("Failed to receive capture constraints: {err}")))?;
            if state.session_stopped || state.constraints.is_some() {
                break;
            }
        }
        if state.session_stopped {
            return Err(capture_error(
                "ext-copy capture session stopped during setup",
            ));
        }
        if state.list_finished {
            return Err(capture_error("Compositor finished the toplevel list during setup"));
        }
        let constraints = state
            .constraints
            .clone()
            .ok_or_else(|| capture_error("Compositor did not advertise capture buffer constraints"))?;
        if constraints.preferred_format().is_none() {
            return Err(capture_error(format!(
                "Compositor advertised no supported wl_shm capture format: {:?}",
                constraints.formats
            )));
        }
        state.constraints_dirty = true;
        let tracker = HyprPlacementTracker::start(selected.identifier.clone()).ok();
        let placement = match tracker.as_ref() {
            Some(tracker) => tracker.shared_state(),
            None => Arc::new(Mutex::new(initial_placement_state(
                &selected,
                fallback_monitor,
            ))),
        };
        let region = options.region.unwrap_or_else(RegionSpec::full);
        let fallback_window = selected.geometry;
        let fallback_monitor_name = selected.monitor_name.clone();
        let mailbox = Arc::new(ExtMailbox::new());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_mailbox = Arc::clone(&mailbox);
        let worker_stop = Arc::clone(&stop);
        let worker_placement = Arc::clone(&placement);
        let worker = thread::Builder::new()
            .name("waytrans-ext-copy".into())
            .spawn(move || {
                worker_loop(
                    conn,
                    queue,
                    state,
                    worker_placement,
                    region,
                    fallback_window,
                    worker_mailbox,
                    worker_stop,
                );
            })
            .map_err(|err| capture_error(format!("Failed to spawn ext-copy worker: {err}")))?;
        Ok(Self {
            mailbox,
            stop,
            worker: Some(worker),
            placement,
            _tracker: tracker,
            fallback_window,
            fallback_monitor,
            fallback_monitor_name,
            region,
            target_identifier: selected.identifier,
            target_title: selected.title,
            target_app_id: selected.app_id,
        })
    }

    pub fn target_identifier(&self) -> &str {
        &self.target_identifier
    }

    pub fn target_window_identity(&self) -> Option<(String, String)> {
        if self.target_title.is_empty() && self.target_app_id.is_empty() {
            return None;
        }
        Some((self.target_title.clone(), self.target_app_id.clone()))
    }

    pub fn drain_events(&self) -> Vec<CaptureEvent> {
        self.mailbox.drain_events()
    }

    fn current_rects(&self) -> (Option<(i32, i32, u32, u32)>, (i32, i32, u32, u32)) {
        let state = self.placement.lock().unwrap();
        let window = state.window_rect.or(self.fallback_window);
        let monitor = state.monitor_rect.unwrap_or(self.fallback_monitor);
        (window, monitor)
    }
}

impl ScreenCapture for ExtToplevelCapture {
    fn capture(&mut self) -> Result<Frame> {
        self.mailbox.capture_wait(Duration::from_millis(250))
    }

    fn capture_fresh(&mut self, timeout: Duration) -> Result<Frame> {
        self.mailbox.capture_fresh_wait(timeout)
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        let (window, monitor) = self.current_rects();
        if let Some((x, y, w, h)) = window.filter(|(_, _, w, h)| *w > 0 && *h > 0) {
            return self.region.to_logical_rect(x, y, w, h);
        }
        let (mx, my, mw, mh) = monitor;
        self.region.to_logical_rect(mx, my, mw, mh)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        let (_, monitor) = self.current_rects();
        monitor
    }

    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }

    fn occluding_rects(&self) -> Vec<Rect> {
        self.placement.lock().unwrap().occluding_rects.clone()
    }

    fn target_window_focused(&self) -> bool {
        let state = self.placement.lock().unwrap();
        if state.closed {
            false
        } else if state.window_rect.is_some() {
            state.target_focused
        } else {
            true
        }
    }

    fn drain_capture_events(&mut self) -> Vec<CaptureEvent> {
        self.mailbox.drain_events()
    }

    fn frame_sequence(&self) -> Option<u64> {
        Some(self.mailbox.latest_seq())
    }
}

impl ExtToplevelCapture {
    pub fn monitor_name(&self) -> Option<String> {
        let state = self.placement.lock().unwrap();
        state
            .monitor_name
            .clone()
            .or_else(|| self.fallback_monitor_name.clone())
    }
}

impl Drop for ExtToplevelCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_tracks_sequence_and_drains_lost_events() {
        let mailbox = ExtMailbox::new();
        assert_eq!(mailbox.latest_seq(), 0);
        mailbox.publish_frame(Frame::new(1, 1, vec![0, 0, 0]));
        assert_eq!(mailbox.latest_seq(), 1);
        mailbox.request_fresh_capture();
        assert!(mailbox.take_fresh_request());
        assert!(!mailbox.take_fresh_request());
        mailbox.publish_event(CaptureEvent::Resized {
            width: 4,
            height: 3,
        });
        mailbox.publish_lost("Captured window was closed");
        let events = mailbox.drain_events();
        assert_eq!(
            events,
            vec![
                CaptureEvent::Resized {
                    width: 4,
                    height: 3,
                },
                CaptureEvent::Lost("Captured window was closed".into()),
            ]
        );
        assert!(mailbox.capture_wait(Duration::from_millis(1)).is_err());
    }

    #[test]
    fn probe_reports_ext_copy_capability_and_missing_list() {
        let support = WaylandProtocolSupport::from_global_interfaces([
            "wl_shm",
            "ext_foreign_toplevel_list_v1",
            "ext_foreign_toplevel_image_capture_source_manager_v1",
            "ext_image_copy_capture_manager_v1",
        ]);
        assert!(support.connected);
        assert!(support.ext_copy_available());
        assert!(support.wlr_foreign_toplevel_manager == false);
        assert!(support.missing_ext_copy_protocols().is_empty());
        assert!(support.has_global("wl_shm"));
        assert!(support.has_global("ext_image_copy_capture_manager_v1"));

        let missing = WaylandProtocolSupport::from_global_interfaces([
            "wx_foreign_toplevel_list_v1",
            "zwlr_foreign_toplevel_manager_v1",
        ]);
        assert!(!missing.ext_copy_available());
        assert!(missing.wlr_foreign_toplevel_manager);
        assert_eq!(
            missing.missing_ext_copy_protocols(),
            vec![
                "ext_foreign_toplevel_list_v1",
                "ext_foreign_toplevel_image_capture_source_manager_v1",
                "ext_image_copy_capture_manager_v1",
                "wl_shm"
            ]
        );
        assert!(!WaylandProtocolSupport::default().connected);
    }

    #[test]
    fn converts_all_supported_formats_to_rgb24() {
        let cases: &[(wl_shm::Format, &[u8])] = &[
            (wl_shm::Format::Argb8888, &[30, 20, 10, 255]),
            (wl_shm::Format::Xrgb8888, &[30, 20, 10, 0]),
            (wl_shm::Format::Abgr8888, &[10, 20, 30, 255]),
            (wl_shm::Format::Xbgr8888, &[10, 20, 30, 0]),
            (wl_shm::Format::Rgb888, &[30, 20, 10]),
            (wl_shm::Format::Bgr888, &[10, 20, 30]),
        ];
        for (format, bytes) in cases {
            let frame = convert_shm_to_rgb24(
                bytes,
                bytes.len(),
                1,
                1,
                *format,
                wl_output::Transform::Normal,
                RegionSpec::full(),
                None,
            )
            .unwrap();
            assert_eq!(frame.width, 1);
            assert_eq!(frame.height, 1);
            assert_eq!(frame.rgb, vec![10, 20, 30], "format {format:?}");
        }
    }

    #[test]
    fn decodes_rgb888_and_bgr888_byte_order() {
        let rgb888 = convert_shm_to_rgb24(
            &[30, 20, 10],
            3,
            1,
            1,
            wl_shm::Format::Rgb888,
            wl_output::Transform::Normal,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!(rgb888.rgb, vec![10, 20, 30]);
        let bgr888 = convert_shm_to_rgb24(
            &[10, 20, 30],
            3,
            1,
            1,
            wl_shm::Format::Bgr888,
            wl_output::Transform::Normal,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!(bgr888.rgb, vec![10, 20, 30]);
    }

    #[test]
    fn converts_with_padded_stride_and_crops_region() {
        let mut data = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                let r = x * 10;
                let g = y * 10;
                let b = 5;
                data.extend_from_slice(&[b, g, r, 255]);
            }
            data.extend_from_slice(&[0, 0, 0, 0]);
        }
        let region = RegionSpec {
            left: 0.0,
            top: 0.0,
            right: 0.5,
            bottom: 1.0,
        };
        let frame = convert_shm_to_rgb24(
            &data,
            16,
            3,
            2,
            wl_shm::Format::Argb8888,
            wl_output::Transform::Normal,
            region,
            None,
        )
        .unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(&frame.rgb[0..3], &[0, 0, 5]);
        assert_eq!(&frame.rgb[3..6], &[10, 0, 5]);
        assert_eq!(&frame.rgb[6..9], &[0, 10, 5]);
        assert_eq!(&frame.rgb[9..12], &[10, 10, 5]);
    }

    #[test]
    fn applies_buffer_transforms_to_upright_orientation() {
        let mut data = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                let r = 10 + x * 10;
                let g = 20 + y * 10;
                data.extend_from_slice(&[r, g, 99, 255]);
            }
        }
        let frame = convert_shm_to_rgb24(
            &data,
            4 * 3,
            3,
            2,
            wl_shm::Format::Abgr8888,
            wl_output::Transform::_90,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!((frame.width, frame.height), (2, 3));
        assert_eq!(&frame.rgb[0..3], &[30, 20, 99]);
        assert_eq!(&frame.rgb[3..6], &[30, 30, 99]);
        assert_eq!(&frame.rgb[9..12], &[20, 30, 99]);
        assert_eq!(&frame.rgb[15..18], &[10, 30, 99]);

        let rotated_180 = convert_shm_to_rgb24(
            &data,
            12,
            3,
            2,
            wl_shm::Format::Abgr8888,
            wl_output::Transform::_180,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!((rotated_180.width, rotated_180.height), (3, 2));
        assert_eq!(&rotated_180.rgb[0..3], &[30, 30, 99]);
        assert_eq!(&rotated_180.rgb[3..6], &[20, 30, 99]);

        let flipped = convert_shm_to_rgb24(
            &data,
            12,
            3,
            2,
            wl_shm::Format::Abgr8888,
            wl_output::Transform::Flipped,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!(&flipped.rgb[0..3], &[30, 20, 99]);
        assert_eq!(&flipped.rgb[3..6], &[20, 20, 99]);

        let flipped_90 = convert_shm_to_rgb24(
            &data,
            12,
            3,
            2,
            wl_shm::Format::Abgr8888,
            wl_output::Transform::Flipped90,
            RegionSpec::full(),
            None,
        )
        .unwrap();
        assert_eq!((flipped_90.width, flipped_90.height), (2, 3));
        assert_eq!(&flipped_90.rgb[0..3], &[10, 20, 99]);
        assert_eq!(&flipped_90.rgb[3..6], &[10, 30, 99]);
        assert_eq!(&flipped_90.rgb[9..12], &[20, 30, 99]);
    }

    #[test]
    fn scales_hidpi_frame_and_crops_after_transform() {
        let data: Vec<u8> = [200u8, 100, 50, 255].repeat(4 * 2);
        let frame = convert_shm_to_rgb24(
            &data,
            16,
            4,
            2,
            wl_shm::Format::Argb8888,
            wl_output::Transform::Normal,
            RegionSpec::full(),
            Some((2, 1)),
        )
        .unwrap();
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.rgb, vec![50, 100, 200, 50, 100, 200]);

        let mut wide = Vec::new();
        for y in 0..2u8 {
            for x in 0..4u8 {
                wide.extend_from_slice(&[x * 10, y * 10, 1, 255]);
            }
        }
        let cropped = convert_shm_to_rgb24(
            &wide,
            16,
            4,
            2,
            wl_shm::Format::Abgr8888,
            wl_output::Transform::_90,
            RegionSpec {
                left: 0.0,
                top: 0.0,
                right: 1.0,
                bottom: 0.5,
            },
            None,
        )
        .unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 2));
        assert_eq!(&cropped.rgb[0..3], &[30, 0, 1]);
        assert_eq!(&cropped.rgb[6..9], &[20, 0, 1]);
    }

    #[test]
    fn rejects_truncated_or_unknown_shm_buffers() {
        let err = convert_shm_to_rgb24(
            &[1, 2, 3],
            4,
            1,
            1,
            wl_shm::Format::Argb8888,
            wl_output::Transform::Normal,
            RegionSpec::full(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, WaytransError::Capture(_)));
        let err = convert_shm_to_rgb24(
            &[0; 16],
            16,
            1,
            1,
            wl_shm::Format::C8,
            wl_output::Transform::Normal,
            RegionSpec::full(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, WaytransError::Capture(_)));
    }

    #[test]
    fn fast_path_matches_general_path_for_supported_formats() {
        let formats = [
            (wl_shm::Format::Argb8888, 4usize),
            (wl_shm::Format::Xrgb8888, 4usize),
            (wl_shm::Format::Abgr8888, 4usize),
            (wl_shm::Format::Xbgr8888, 4usize),
            (wl_shm::Format::Rgb888, 3usize),
            (wl_shm::Format::Bgr888, 3usize),
        ];
        let regions = [
            RegionSpec::full(),
            RegionSpec {
                left: 0.2,
                top: 0.25,
                right: 0.8,
                bottom: 1.0,
            },
        ];
        for (format, bpp) in formats {
            let width = 5u32;
            let height = 4u32;
            let stride = width as usize * bpp + 2;
            let mut data = vec![0u8; stride * height as usize];
            for y in 0..height {
                for x in 0..width {
                    let offset = y as usize * stride + x as usize * bpp;
                    for byte in 0..bpp {
                        data[offset + byte] = (x * 31 + y * 17 + byte as u32 * 13) as u8;
                    }
                }
            }
            for region in regions {
                let fast = convert_shm_to_rgb24_impl(
                    &data,
                    stride,
                    width,
                    height,
                    format,
                    wl_output::Transform::Normal,
                    region,
                    None,
                    true,
                )
                .unwrap();
                let general = convert_shm_to_rgb24_impl(
                    &data,
                    stride,
                    width,
                    height,
                    format,
                    wl_output::Transform::Normal,
                    region,
                    None,
                    false,
                )
                .unwrap();
                assert_eq!(fast.width, general.width);
                assert_eq!(fast.height, general.height);
                assert_eq!(fast.rgb, general.rgb, "format {format:?} region {region:?}");
            }
        }
    }

    #[test]
    fn constraints_select_supported_format_and_ignore_bad_formats() {
        let constraints = CaptureConstraints {
            width: 800,
            height: 600,
            formats: vec![wl_shm::Format::C8, wl_shm::Format::Abgr8888],
        };
        assert_eq!(
            constraints.preferred_format(),
            Some(wl_shm::Format::Abgr8888)
        );
        let empty = CaptureConstraints {
            width: 800,
            height: 600,
            formats: vec![wl_shm::Format::C8],
        };
        assert_eq!(empty.preferred_format(), None);
    }
}
