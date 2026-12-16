pub mod capture;
pub mod desktop;
pub mod overlay;

pub use capture::{bgra_surface_to_rgb_frame, compute_scan_crop, WindowsCapture};
pub use desktop::{
    copy_to_clipboard, get_active_monitor_geometry, get_active_window_identity,
    get_open_window_identities, notify_fallback, signal_stop_live, WindowsLiveInstance,
    LIVE_MUTEX_NAME, LIVE_STOP_EVENT_NAME,
};
pub use overlay::{
    inplace_palette, prepare_layout_items, rasterize_subtitles_bgra, PreparedOverlayItem,
    WindowsOverlay, OVERLAY_EX_STYLE_MASK, WDA_EXCLUDEFROMCAPTURE_FLAG,
};
