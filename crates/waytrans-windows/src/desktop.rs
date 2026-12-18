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
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowTextW,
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

    pub fn get_active_window_identity() -> Option<(String, String)> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut title_buf = [0u16; 512];
            let title_len = GetWindowTextW(hwnd, &mut title_buf) as usize;
            let mut class_buf = [0u16; 256];
            let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
            let title = String::from_utf16_lossy(&title_buf[..title_len]);
            let class = String::from_utf16_lossy(&class_buf[..class_len]);
            if title.is_empty() && class.is_empty() {
                None
            } else {
                Some((title, class))
            }
        }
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

#[cfg(target_os = "windows")]
pub use win_desktop::{
    copy_to_clipboard, get_active_monitor_geometry, get_active_window_identity, notify_fallback,
    signal_stop_live, WindowsLiveInstance,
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

pub fn get_open_window_identities() -> Vec<(String, String)> {
    get_active_window_identity().into_iter().collect()
}

#[cfg(not(target_os = "windows"))]
pub fn copy_to_clipboard(_text: &str) {}

#[cfg(not(target_os = "windows"))]
pub fn notify_fallback(title: &str, body: &str, app: &str) {
    tracing::info!("[{app}] {title}: {body}");
}
