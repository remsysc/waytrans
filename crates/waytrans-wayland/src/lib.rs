#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
pub mod desktop;
#[cfg(target_os = "linux")]
pub mod overlay;
#[cfg(target_os = "linux")]
pub mod portal;

#[cfg(target_os = "linux")]
pub use capture::{
    check_capture_dependencies, check_slurp_dependency, get_active_monitor_geometry,
    get_active_window_identity, get_monitor_for_point, get_open_window_identities,
    select_region_slurp, CaptureBackendPreference, GrimCapture, WaylandCapture,
};
#[cfg(target_os = "linux")]
pub use desktop::{copy_to_clipboard, notify_fallback};
#[cfg(target_os = "linux")]
pub use overlay::WaylandLayerOverlay;
#[cfg(target_os = "linux")]
pub use portal::PipeWirePortalCapture;
