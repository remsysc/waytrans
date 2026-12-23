pub mod capture;
pub mod desktop;
pub mod overlay;
pub mod portal;

pub use capture::{
    check_capture_dependencies, check_slurp_dependency, compute_hypr_occluding_rects,
    get_active_monitor_geometry, get_active_window_identity, get_monitor_for_point,
    get_open_window_identities, select_region_slurp, which_exists, CaptureBackendPreference,
    GrimCapture, WaylandCapture,
};
pub use desktop::{copy_to_clipboard, notify_fallback};
pub use overlay::{render_items_to_pixmap_clipped, WaylandLayerOverlay};
pub use portal::PipeWirePortalCapture;
