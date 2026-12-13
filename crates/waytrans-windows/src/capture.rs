use waytrans_core::{Frame, Result, ScreenCapture, WaytransError};

/// Compute the relative crop rectangle inside a monitor capture surface.
pub fn compute_scan_crop(
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    scan_x: i32,
    scan_y: i32,
    scan_w: u32,
    scan_h: u32,
) -> (u32, u32, u32, u32) {
    let rel_x = (scan_x - mon_x).clamp(0, mon_w.saturating_sub(1) as i32) as u32;
    let rel_y = (scan_y - mon_y).clamp(0, mon_h.saturating_sub(1) as i32) as u32;
    let max_w = mon_w.saturating_sub(rel_x).max(1);
    let max_h = mon_h.saturating_sub(rel_y).max(1);
    (rel_x, rel_y, scan_w.min(max_w).max(1), scan_h.min(max_h).max(1))
}

/// Convert a pitched BGRA8 WGC/DXGI staging buffer into a cropped packed RGB24 `Frame`.
pub fn bgra_surface_to_rgb_frame(
    bgra: &[u8],
    row_pitch: usize,
    src_w: u32,
    src_h: u32,
    crop: (u32, u32, u32, u32),
) -> Result<Frame> {
    let (cx, cy, cw, ch) = crop;
    if cw == 0 || ch == 0 || cx + cw > src_w || cy + ch > src_h {
        return Err(WaytransError::Capture(format!(
            "crop ({cx},{cy},{cw}x{ch}) exceeds surface bounds ({src_w}x{src_h})"
        )));
    }
    let min_row_bytes = (cx + cw) as usize * 4;
    if row_pitch < min_row_bytes {
        return Err(WaytransError::Capture(format!(
            "row pitch {row_pitch} smaller than required row bytes {min_row_bytes}"
        )));
    }
    let needed = (cy + ch - 1) as usize * row_pitch + min_row_bytes;
    if bgra.len() < needed {
        return Err(WaytransError::Capture(format!(
            "BGRA buffer too small: got {} bytes, need at least {needed}",
            bgra.len()
        )));
    }

    let mut rgb = Vec::with_capacity((cw * ch * 3) as usize);
    for row in 0..ch as usize {
        let row_start = (cy as usize + row) * row_pitch + cx as usize * 4;
        let row_slice = &bgra[row_start..row_start + cw as usize * 4];
        for px in row_slice.chunks_exact(4) {
            // BGRA -> RGB
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
    }
    Ok(Frame::new(cw, ch, rgb))
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use windows::core::Interface;
    use windows::Foundation::TypedEventHandler;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    use super::{bgra_surface_to_rgb_frame, compute_scan_crop};
    use waytrans_core::{Frame, Result, WaytransError};

    pub struct WgcState {
        d3d_device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        frame_pool: Direct3D11CaptureFramePool,
        _session: GraphicsCaptureSession,
        _item: GraphicsCaptureItem,
        arrived_rx: Receiver<()>,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
    }

    // Safety: WgcState is owned exclusively by the live capture loop thread.
    unsafe impl Send for WgcState {}

    impl WgcState {
        pub fn open(
            scan_x: i32,
            scan_y: i32,
            scan_w: u32,
            scan_h: u32,
            mon_x: i32,
            mon_y: i32,
            mon_w: u32,
            mon_h: u32,
        ) -> Result<Self> {
            unsafe {
                let _ = RoInitialize(RO_INIT_MULTITHREADED);
            }
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| WaytransError::Capture(format!("D3D11CreateDevice failed: {e}")))?;
            }
            let d3d_device = device
                .ok_or_else(|| WaytransError::Capture("D3D11CreateDevice returned null device".into()))?;
            let d3d_context = context
                .ok_or_else(|| WaytransError::Capture("D3D11CreateDevice returned null context".into()))?;

            let dxgi_device: IDXGIDevice = d3d_device
                .cast()
                .map_err(|e| WaytransError::Capture(format!("IDXGIDevice cast failed: {e}")))?;
            let inspectable = unsafe {
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).map_err(|e| {
                    WaytransError::Capture(format!(
                        "CreateDirect3D11DeviceFromDXGIDevice failed: {e}"
                    ))
                })?
            };
            let winrt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| WaytransError::Capture(format!("IDirect3DDevice cast failed: {e}")))?;

            let hmonitor = unsafe {
                MonitorFromPoint(
                    POINT {
                        x: mon_x + (mon_w as i32 / 2),
                        y: mon_y + (mon_h as i32 / 2),
                    },
                    MONITOR_DEFAULTTOPRIMARY,
                )
            };
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .map_err(|e| {
                    WaytransError::Capture(format!("IGraphicsCaptureItemInterop unavailable: {e}"))
                })?;
            let item: GraphicsCaptureItem = unsafe {
                interop.CreateForMonitor(hmonitor).map_err(|e| {
                    WaytransError::Capture(format!("CreateForMonitor failed: {e}"))
                })?
            };
            let size = item
                .Size()
                .map_err(|e| WaytransError::Capture(format!("GraphicsCaptureItem::Size failed: {e}")))?;

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .map_err(|e| {
                WaytransError::Capture(format!("Direct3D11CaptureFramePool failed: {e}"))
            })?;

            let (tx, arrived_rx) = mpsc::channel();
            let handler = TypedEventHandler::new(move |_, _| {
                let _ = tx.send(());
                Ok(())
            });
            frame_pool
                .FrameArrived(&handler)
                .map_err(|e| WaytransError::Capture(format!("FrameArrived registration failed: {e}")))?;

            let session = frame_pool
                .CreateCaptureSession(&item)
                .map_err(|e| WaytransError::Capture(format!("CreateCaptureSession failed: {e}")))?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetIsBorderRequired(false);
            session
                .StartCapture()
                .map_err(|e| WaytransError::Capture(format!("StartCapture failed: {e}")))?;

            Ok(Self {
                d3d_device,
                d3d_context,
                frame_pool,
                _session: session,
                _item: item,
                arrived_rx,
                mon_x,
                mon_y,
                mon_w,
                mon_h,
                scan_x,
                scan_y,
                scan_w,
                scan_h,
            })
        }

        pub fn capture_frame(&mut self) -> Result<Frame> {
            let mut latest = None;
            while let Ok(f) = self.frame_pool.TryGetNextFrame() {
                latest = Some(f);
            }
            if latest.is_none() {
                let _ = self.arrived_rx.recv_timeout(Duration::from_millis(250));
                while let Ok(f) = self.frame_pool.TryGetNextFrame() {
                    latest = Some(f);
                }
            }
            let frame = latest.ok_or_else(|| {
                WaytransError::Capture("Timed out waiting for Windows.Graphics.Capture frame".into())
            })?;
            let surface = frame
                .Surface()
                .map_err(|e| WaytransError::Capture(format!("Frame::Surface failed: {e}")))?;
            let access: IDirect3DDxgiInterfaceAccess = surface
                .cast()
                .map_err(|e| WaytransError::Capture(format!("DXGI surface access failed: {e}")))?;
            let tex: ID3D11Texture2D = unsafe {
                access
                    .GetInterface()
                    .map_err(|e| WaytransError::Capture(format!("GetInterface failed: {e}")))?
            };

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut desc) };

            let mut staging_desc = desc;
            staging_desc.Usage = D3D11_USAGE_STAGING;
            staging_desc.BindFlags = 0;
            staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            staging_desc.MiscFlags = 0;

            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe {
                self.d3d_device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(|e| WaytransError::Capture(format!("CreateTexture2D failed: {e}")))?;
            }
            let staging = staging
                .ok_or_else(|| WaytransError::Capture("CreateTexture2D returned null".into()))?;

            unsafe {
                self.d3d_context.CopyResource(&staging, &tex);
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.d3d_context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| WaytransError::Capture(format!("Map staging texture failed: {e}")))?;
            }
            let slice_len = mapped.RowPitch as usize * desc.Height as usize;
            let bytes =
                unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, slice_len) };
            let crop = compute_scan_crop(
                self.mon_x,
                self.mon_y,
                desc.Width,
                desc.Height,
                self.scan_x,
                self.scan_y,
                self.scan_w,
                self.scan_h,
            );
            let result = bgra_surface_to_rgb_frame(
                bytes,
                mapped.RowPitch as usize,
                desc.Width,
                desc.Height,
                crop,
            );
            unsafe {
                self.d3d_context.Unmap(&staging, 0);
            }
            result
        }
    }
}

/// Windows screen capture backend (`Windows.Graphics.Capture` + D3D11).
pub struct WindowsCapture {
    scan_x: i32,
    scan_y: i32,
    scan_w: u32,
    scan_h: u32,
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    #[cfg(target_os = "windows")]
    wgc: Option<win_impl::WgcState>,
}

impl WindowsCapture {
    pub fn new(
        scan_x: i32,
        scan_y: i32,
        scan_w: u32,
        scan_h: u32,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> Result<Self> {
        #[cfg(target_os = "windows")]
        let wgc = Some(win_impl::WgcState::open(
            scan_x, scan_y, scan_w, scan_h, mon_x, mon_y, mon_w, mon_h,
        )?);
        Ok(Self {
            scan_x,
            scan_y,
            scan_w,
            scan_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            #[cfg(target_os = "windows")]
            wgc,
        })
    }
}

impl ScreenCapture for WindowsCapture {
    fn capture(&mut self) -> Result<Frame> {
        #[cfg(target_os = "windows")]
        {
            if let Some(ref mut wgc) = self.wgc {
                return wgc.capture_frame();
            }
        }
        Err(WaytransError::Capture(
            "WindowsCapture requires running on Windows (Windows.Graphics.Capture)".into(),
        ))
    }

    fn scan_geometry(&self) -> (i32, i32, u32, u32) {
        (self.scan_x, self.scan_y, self.scan_w, self.scan_h)
    }

    fn monitor_geometry(&self) -> (i32, i32, u32, u32) {
        (self.mon_x, self.mon_y, self.mon_w, self.mon_h)
    }

    fn captures_own_overlay(&self) -> bool {
        // Windows WDA_EXCLUDEFROMCAPTURE excludes the overlay window natively.
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_pitched_bgra_surface_with_scan_crop_to_rgb24() {
        // 4x3 BGRA surface with 24-byte row pitch (16 bytes pixels + 8 bytes padding)
        let pitch = 24usize;
        let mut buf = vec![0u8; pitch * 3];
        // Pixel (1, 1) -> B=10, G=20, R=30, A=255
        let idx11 = 1 * pitch + 1 * 4;
        buf[idx11..idx11 + 4].copy_from_slice(&[10, 20, 30, 255]);
        // Pixel (2, 1) -> B=40, G=50, R=60, A=255
        let idx21 = 1 * pitch + 2 * 4;
        buf[idx21..idx21 + 4].copy_from_slice(&[40, 50, 60, 255]);

        let frame = bgra_surface_to_rgb_frame(&buf, pitch, 4, 3, (1, 1, 2, 1)).unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgb, vec![30, 20, 10, 60, 50, 40]);
    }

    #[test]
    fn computes_clamped_bottom_zone_crop_on_secondary_monitor() {
        let crop = compute_scan_crop(1920, 0, 2560, 1440, 1920, 936, 2560, 504);
        assert_eq!(crop, (0, 936, 2560, 504));
    }

    #[test]
    fn rejects_out_of_bounds_crop_or_truncated_buffer() {
        let buf = vec![0u8; 16];
        assert!(bgra_surface_to_rgb_frame(&buf, 16, 4, 2, (0, 0, 4, 2)).is_err());
        assert!(bgra_surface_to_rgb_frame(&buf, 16, 4, 1, (2, 0, 4, 1)).is_err());
    }

    #[test]
    fn windows_capture_reports_overlay_excluded() {
        let cap = WindowsCapture {
            scan_x: 0,
            scan_y: 0,
            scan_w: 2560,
            scan_h: 1440,
            mon_x: 0,
            mon_y: 0,
            mon_w: 2560,
            mon_h: 1440,
            #[cfg(target_os = "windows")]
            wgc: None,
        };
        assert!(!cap.captures_own_overlay());
        assert_eq!(cap.scan_geometry(), (0, 0, 2560, 1440));
    }
}
