/// Windows single-instance named mutex + stop event, monitor geometry, active window identity,
/// and clipboard helpers.

pub const LIVE_MUTEX_NAME: &str = "Local\\waytrans_live_instance";
pub const LIVE_STOP_EVENT_NAME: &str = "Local\\waytrans_live_stop";

#[cfg(target_os = "windows")]
mod win_desktop {
    use std::ptr;

    use windows::core::{PCWSTR, w};
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HGLOBAL};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, ResetEvent, SetEvent, WaitForSingleObject,
        EVENT_MODIFY_STATE,
    };
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowTextW, IsWindowVisible,
    };

    const CF_UNICODETEXT: u32 = 13;

    pub struct WindowsLiveInstance {
        mutex: HANDLE,
        stop_event: HANDLE,
    }

    unsafe impl Send for WindowsLiveInstance {}

    impl WindowsLiveInstance {
        /// Acquire the single-instance named mutex. Returns `None` if another instance already holds it.
        pub fn acquire() -> Option<Self> {
            unsafe {
                let mutex = CreateMutexW(None, false, w!("Local\\waytrans_live_instance")).ok()?;
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(mutex);
                    return None;
                }
                let stop_event =
                    CreateEventW(None, true, false, w!("Local\\waytrans_live_stop")).ok()?;
                let _ = ResetEvent(stop_event);
                Some(Self { mutex, stop_event })
            }
        }

        /// Non-blocking check for whether another invocation signaled stop.
        pub fn stop_requested(&self) -> bool {
            unsafe { WaitForSingleObject(self.stop_event, 0).0 == 0 }
        }
    }

    impl Drop for WindowsLiveInstance {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.stop_event);
                let _ = CloseHandle(self.mutex);
            }
        }
    }

    pub fn signal_stop_live() -> bool {
        unsafe {
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\waytrans_live_stop")) {
                let ok = SetEvent(ev).is_ok();
                let _ = CloseHandle(ev);
                return ok;
            }
            false
        }
    }

    pub fn get_active_monitor_geometry() -> (i32, i32, u32, u32) {
        unsafe {
            let hwnd = GetForegroundWindow();
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut info).as_bool() {
                let r = info.rcMonitor;
                let w = (r.right - r.left).max(1) as u32;
                let h = (r.bottom - r.top).max(1) as u32;
                return (r.left, r.top, w, h);
            }
        }
        (0, 0, 1920, 1080)
    }

    unsafe fn window_identity_from_hwnd(hwnd: HWND) -> Option<(String, String)> {
        if hwnd.0.is_null() {
            return None;
        }
        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, &mut title_buf) as usize;
        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len]);
        let class = String::from_utf16_lossy(&class_buf[..class_len]);
        if title.trim().is_empty() && class.trim().is_empty() {
            None
        } else {
            Some((title, class))
        }
    }

    pub fn get_active_window_identity() -> Option<(String, String)> {
        unsafe { window_identity_from_hwnd(GetForegroundWindow()) }
    }

    unsafe extern "system" fn enum_window_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() {
            if let Some(pair) = window_identity_from_hwnd(hwnd) {
                let out = &mut *(lparam.0 as *mut Vec<(String, String)>);
                out.push(pair);
            }
        }
        BOOL(1)
    }

    pub fn get_open_window_identities() -> Vec<(String, String)> {
        let focused = get_active_window_identity();
        let mut open = Vec::new();
        unsafe {
            let lparam = LPARAM(&mut open as *mut Vec<(String, String)> as isize);
            let _ = EnumWindows(Some(enum_window_callback), lparam);
        }
        super::order_open_window_identities(focused, open)
    }

    pub fn copy_to_clipboard(text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(None).is_err() {
                return;
            }
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
                let dst = GlobalLock(hmem) as *mut u16;
                if !dst.is_null() {
                    ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
                    let _ = GlobalUnlock(hmem);
                    let _ = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0)));
                }
            }
            let _ = CloseClipboard();
        }
    }

    pub fn notify_fallback(title: &str, body: &str, app: &str) {
        let _ = PCWSTR::null();
        let _ = HGLOBAL(ptr::null_mut());
        tracing::info!("[{app}] {title}: {body}");
    }
}

/// Order open top-level window `(title, class)` pairs with the focused window
/// first, followed by other open windows in enumeration order (deduplicated),
/// matching Wayland's `get_open_window_identities` ordering contract.
pub fn order_open_window_identities(
    focused: Option<(String, String)>,
    open_windows: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut push_unique = |pair: (String, String)| {
        if pair.0.trim().is_empty() && pair.1.trim().is_empty() {
            return;
        }
        if !out.contains(&pair) {
            out.push(pair);
        }
    };
    if let Some(active) = focused {
        push_unique(active);
    }
    for win in open_windows {
        push_unique(win);
    }
    out
}

#[cfg(target_os = "windows")]
pub use win_desktop::{
    copy_to_clipboard, get_active_monitor_geometry, get_active_window_identity,
    get_open_window_identities, notify_fallback, signal_stop_live, WindowsLiveInstance,
};

#[cfg(not(target_os = "windows"))]
pub struct WindowsLiveInstance;

#[cfg(not(target_os = "windows"))]
impl WindowsLiveInstance {
    pub fn acquire() -> Option<Self> {
        None
    }
    pub fn stop_requested(&self) -> bool {
        false
    }
}

#[cfg(not(target_os = "windows"))]
pub fn signal_stop_live() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn get_active_monitor_geometry() -> (i32, i32, u32, u32) {
    (0, 0, 1920, 1080)
}

#[cfg(not(target_os = "windows"))]
pub fn get_active_window_identity() -> Option<(String, String)> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn get_open_window_identities() -> Vec<(String, String)> {
    order_open_window_identities(get_active_window_identity(), Vec::new())
}

#[cfg(not(target_os = "windows"))]
pub fn copy_to_clipboard(_text: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn notify_fallback(title: &str, body: &str, app: &str) {
    tracing::info!("[{app}] {title}: {body}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use waytrans_core::translator::find_profile_for_windows;

    #[test]
    fn orders_focused_window_first_and_preserves_other_open_windows_without_duplicates() {
        let focused = Some(("Windows Terminal".to_string(), "CASCADIA_HOSTING_WINDOW_CLASS".to_string()));
        let open = vec![
            ("".to_string(), "   ".to_string()),
            ("Persona 4 Golden".to_string(), "P4G_Class".to_string()),
            ("Windows Terminal".to_string(), "CASCADIA_HOSTING_WINDOW_CLASS".to_string()),
            ("Discord".to_string(), "Chrome_WidgetWin_1".to_string()),
            ("Persona 4 Golden".to_string(), "P4G_Class".to_string()),
        ];

        let ordered = order_open_window_identities(focused, open);
        assert_eq!(
            ordered,
            vec![
                ("Windows Terminal".to_string(), "CASCADIA_HOSTING_WINDOW_CLASS".to_string()),
                ("Persona 4 Golden".to_string(), "P4G_Class".to_string()),
                ("Discord".to_string(), "Chrome_WidgetWin_1".to_string()),
            ]
        );
    }

    #[test]
    fn falls_back_to_background_open_window_for_profile_matching() {
        let windows = order_open_window_identities(
            Some(("PowerShell".to_string(), "ConsoleWindowClass".to_string())),
            vec![
                ("PowerShell".to_string(), "ConsoleWindowClass".to_string()),
                ("Persona 4 Golden".to_string(), "P4G".to_string()),
            ],
        );
        let empty_dir = std::env::temp_dir().join("waytrans_tr5_empty_profiles");
        let _ = std::fs::create_dir_all(&empty_dir);
        let matched = find_profile_for_windows(&windows, Some(&empty_dir));
        let _ = std::fs::remove_dir_all(&empty_dir);

        assert_eq!(matched.as_deref(), Some("persona4"));
    }
}
