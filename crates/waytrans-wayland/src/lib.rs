pub mod capture;
pub mod desktop;
pub mod ext_copy;
pub mod overlay;
pub mod placement;
pub mod portal;

pub use capture::{
    check_capture_dependencies, check_slurp_dependency, compute_hypr_occluding_rects,
    get_active_monitor_geometry, get_active_window_identity, get_monitor_for_point,
    get_open_window_identities, query_hypr_monitors_info,
    query_hypr_windows_info, select_region_slurp, which_exists, CaptureBackendPreference,
    CaptureOpenOptions, GrimCapture, HyprMonitorInfo, HyprWindowInfo, WaylandCapture,
};
pub use desktop::{copy_to_clipboard, notify_fallback};
pub use ext_copy::{
    convert_shm_to_rgb24, list_ext_toplevels, probe_wayland_protocols, ExtToplevelCapture,
    WaylandProtocolSupport,
};
pub use overlay::{render_items_to_pixmap_clipped, WaylandLayerOverlay};
pub use placement::{
    find_single_window_containing_rect, hypr_active_window_stable_id, hypr_ipc_paths,
    hypr_ipc_request, hypr_ipc_status, parse_hypr_socket2_line, select_target_toplevel,
    HyprPlacementState, HyprPlacementTracker, HyprSocket2Event, ToplevelEntry,
};
pub use portal::PipeWirePortalCapture;
