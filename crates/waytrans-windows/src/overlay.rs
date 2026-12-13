use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Transform};
use waytrans_core::layout::{compute_inplace_wrap_width, resolve_subtitle_collisions};
#[cfg(not(target_os = "windows"))]
use waytrans_core::WaytransError;
use waytrans_core::{OverlayAppearance, OverlayItem, OverlayRenderer, OverlayStyle, Rect, Result};

/// Win32 extended window styles for click-through topmost layered overlay:
/// `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`.
pub const OVERLAY_EX_STYLE_MASK: u32 = 0x0008_0000 | 0x0000_0020 | 0x0000_0008 | 0x0000_0080 | 0x0800_0000;
/// `WDA_EXCLUDEFROMCAPTURE` flag passed to `SetWindowDisplayAffinity`.
pub const WDA_EXCLUDEFROMCAPTURE_FLAG: u32 = 0x0000_0011;

#[derive(Clone, Debug)]
pub struct PreparedOverlayItem {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub font_size: f32,
    pub text: String,
    pub style: OverlayStyle,
    pub bg_rgba: Option<[u8; 4]>,
}

pub fn inplace_palette(bg_rgba: Option<[u8; 4]>) -> ([u8; 4], [u8; 3]) {
    OverlayAppearance::default().resolve_inplace_palette(bg_rgba)
}

#[inline]
fn blend_pixel_premul(dst: &mut PremultipliedColorU8, sr: u8, sg: u8, sb: u8, sa: u8) {
    let sa_u32 = sa as u32;
    let inv_a = 255 - sa_u32;
    let src_r = (sr as u32 * sa_u32 + 127) / 255;
    let src_g = (sg as u32 * sa_u32 + 127) / 255;
    let src_b = (sb as u32 * sa_u32 + 127) / 255;

    let out_r = (src_r + (dst.red() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_g = (src_g + (dst.green() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_b = (src_b + (dst.blue() as u32 * inv_a + 127) / 255).min(255) as u8;
    let out_a = (sa_u32 + (dst.alpha() as u32 * inv_a + 127) / 255).min(255) as u8;

    if let Some(px) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
        *dst = px;
    }
}

fn fill_rounded_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
) {
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, tiny_skia::FillRule::Winding, Transform::identity(), None);
    }
}

fn render_text_glyphs(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    buf: &Buffer,
    origin_x: i32,
    origin_y: i32,
    color: TextColor,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pixels = pixmap.pixels_mut();
    buf.draw(font_system, swash_cache, color, |gx, gy, gw, gh, c| {
        let a = c.a();
        if a == 0 || gw == 0 || gh == 0 {
            return;
        }
        let x0 = (origin_x + gx).max(0);
        let y0 = (origin_y + gy).max(0);
        let x1 = (origin_x + gx + gw as i32).min(pw);
        let y1 = (origin_y + gy + gh as i32).min(ph);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (r, g, b) = (c.r(), c.g(), c.b());
        let stride = pw as usize;
        for py in y0..y1 {
            let row = py as usize * stride;
            for px in x0..x1 {
                blend_pixel_premul(&mut pixels[row + px as usize], r, g, b, a);
            }
        }
    });
}

fn measure_text(
    font_system: &mut FontSystem,
    text: &str,
    font_size: f32,
    max_width: Option<f32>,
    font_family: Option<&str>,
) -> (Buffer, f32, f32) {
    let line_h = (font_size * 1.28).ceil();
    let mut buf = Buffer::new(font_system, Metrics::new(font_size, line_h));
    buf.set_wrap(
        font_system,
        if max_width.is_some() {
            Wrap::WordOrGlyph
        } else {
            Wrap::None
        },
    );
    buf.set_size(font_system, max_width, None);
    let family = font_family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Family::Name)
        .unwrap_or(Family::SansSerif);
    let attrs = Attrs::new().family(family).weight(Weight::BOLD);
    buf.set_text(font_system, text, attrs, Shaping::Advanced);
    buf.shape_until_scroll(font_system, false);

    let mut max_w = 0.0_f32;
    let mut total_h = 0.0_f32;
    let mut line_count = 0usize;
    for run in buf.layout_runs() {
        max_w = max_w.max(run.line_w);
        total_h = total_h.max(run.line_top + line_h);
        line_count += 1;
    }
    if line_count == 0 {
        total_h = line_h;
    }
    (buf, max_w.ceil(), total_h.ceil())
}

/// Rasterize prepared subtitle items into a premultiplied BGRA32 buffer for Win32 `UpdateLayeredWindow`.
pub fn rasterize_subtitles_bgra(
    width: u32,
    height: u32,
    items: &[PreparedOverlayItem],
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    font_family: Option<&str>,
) -> Vec<u8> {
    let total = (width as usize) * (height as usize) * 4;
    if total == 0 || items.is_empty() {
        return vec![0u8; total];
    }
    let Some(mut pixmap) = Pixmap::new(width, height) else {
        return vec![0u8; total];
    };

    for item in items {
        let pad_x = if item.style == OverlayStyle::Inplace { 10.0 } else { 2.0 };
        let text_max_w = (item.w as f32 - pad_x * 2.0).max(20.0);
        let (buf, _tw, th) =
            measure_text(font_system, &item.text, item.font_size, Some(text_max_w), font_family);

        if item.style == OverlayStyle::Inplace {
            let ([bg_r, bg_g, bg_b, bg_a], [fg_r, fg_g, fg_b]) = inplace_palette(item.bg_rgba);
            fill_rounded_rect(
                &mut pixmap,
                item.x as f32,
                item.y as f32,
                item.w as f32,
                item.h as f32,
                3.0,
                Color::from_rgba8(bg_r, bg_g, bg_b, bg_a),
            );
            let text_y = item.y + ((item.h as f32 - th) / 2.0).max(2.0).round() as i32;
            render_text_glyphs(
                &mut pixmap,
                font_system,
                swash_cache,
                &buf,
                item.x + pad_x as i32,
                text_y,
                TextColor::rgb(fg_r, fg_g, fg_b),
            );
        } else {
            let tx = item.x + pad_x as i32;
            let ty = item.y;
            let outline = TextColor::rgb(0, 0, 0);
            for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1), (-1, 1), (1, -1)] {
                render_text_glyphs(&mut pixmap, font_system, swash_cache, &buf, tx + ox, ty + oy, outline);
            }
            render_text_glyphs(
                &mut pixmap,
                font_system,
                swash_cache,
                &buf,
                tx,
                ty,
                TextColor::rgb(255, 255, 255),
            );
        }
    }

    // tiny-skia stores premultiplied RGBA; Win32 UpdateLayeredWindow expects premultiplied BGRA.
    let mut bgra = pixmap.take();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    bgra
}

pub fn prepare_layout_items(
    items: &mut [OverlayItem],
    source_obstacles: &[Rect],
    style: OverlayStyle,
    scan_offset: (i32, i32),
    mon_w: i32,
    mon_h: i32,
    font_system: &mut FontSystem,
    font_family: Option<&str>,
) -> (Vec<PreparedOverlayItem>, Vec<Rect>) {
    let items_snapshot = items.to_vec();
    let mut resolved_fonts = Vec::with_capacity(items.len());

    for item in items.iter_mut() {
        let mut font_px = (item.font_size.max(8) as f32 * 1.15).clamp(10.0, 96.0);
        let src_h = (item.src_bottom_mon - item.src_top_mon).max(0);
        let src_w = item.src_w.max(0);

        if style == OverlayStyle::Inplace {
            let pad_x: i32 = 10;
            let pad_y: i32 = 6;
            let cover_pad_x = ((src_h as f32 * 0.14).round() as i32).clamp(6, 14);
            let cover_pad_y = ((src_h as f32 * 0.12).round() as i32).clamp(5, 10);

            let item_x0 = item.src_left_mon;
            let item_x1 = item_x0 + src_w.max(item.max_width);

            let prev_above_bottom = items_snapshot
                .iter()
                .filter(|other| {
                    other.src_top_mon < item.src_top_mon - 8
                        && other.src_bottom_mon <= item.src_top_mon + 4
                        && {
                            let ox0 = other.src_left_mon;
                            let ox1 = ox0 + other.src_w.max(other.max_width);
                            item_x0 < ox1 && ox0 < item_x1
                        }
                })
                .map(|other| other.src_bottom_mon)
                .max();

            let next_below_top = items_snapshot
                .iter()
                .filter(|other| {
                    other.src_top_mon > item.src_top_mon + 8
                        && other.src_top_mon >= item.src_bottom_mon - 4
                        && {
                            let ox0 = other.src_left_mon;
                            let ox1 = ox0 + other.src_w.max(other.max_width);
                            item_x0 < ox1 && ox0 < item_x1
                        }
                })
                .map(|other| other.src_top_mon)
                .min();

            let prev_left_right = items_snapshot
                .iter()
                .filter(|other| {
                    other.src_top_mon < item.src_bottom_mon + 4
                        && other.src_bottom_mon > item.src_top_mon - 4
                        && other.src_left_mon + other.src_w <= item.src_left_mon + 4
                })
                .map(|other| other.src_left_mon + other.src_w)
                .max();

            let mut cover_left = (item.src_left_mon - cover_pad_x).max(4);
            if let Some(lr) = prev_left_right {
                cover_left = cover_left.max(lr + 2).min(item.src_left_mon.max(4));
            }
            let cover_right = (item.src_left_mon + src_w + cover_pad_x).min(mon_w - 4);

            let mut cover_top = (item.src_top_mon - cover_pad_y).max(4);
            if let Some(ab) = prev_above_bottom {
                cover_top = cover_top.max(ab + 2).min(item.src_top_mon.max(4));
            }
            let mut cover_bottom = (item.src_bottom_mon + cover_pad_y).min(mon_h - 4);
            if let Some(nt) = next_below_top {
                cover_bottom = cover_bottom.min((nt - 2).max(cover_top));
            }

            let avail_w = (mon_w - cover_left - 4).max(80);
            let mut probe = item.clone();
            probe.pos_x = cover_left;
            let col_limit =
                compute_inplace_wrap_width(&probe, avail_w, &items_snapshot, source_obstacles);
            let min_cover_w = if src_w > 0 {
                col_limit.min((cover_right - cover_left).max(src_w))
            } else {
                0
            };
            let min_cover_h = (cover_bottom - cover_top).max(0);
            let max_allowed_h = next_below_top
                .map(|nt| (nt - cover_top - 2).max(24))
                .or_else(|| Some((mon_h - cover_top - 4).max(40)));

            let measure_box = |fs: &mut FontSystem, fpx: f32| -> (i32, i32) {
                let (_, nat_w, nat_h) = measure_text(fs, &item.trans, fpx, None, font_family);
                if (nat_w as i32 + pad_x * 2) > col_limit {
                    let (_, _, wrap_h) = measure_text(
                        fs,
                        &item.trans,
                        fpx,
                        Some((col_limit - pad_x * 2).max(40) as f32),
                        font_family,
                    );
                    (col_limit, wrap_h as i32 + pad_y * 2)
                } else {
                    (
                        avail_w.min(min_cover_w.max(nat_w as i32 + pad_x * 2)),
                        nat_h as i32 + pad_y * 2,
                    )
                }
            };

            let (mut render_w, mut measured_h) = measure_box(font_system, font_px);
            if let Some(max_h) = max_allowed_h {
                while measured_h > max_h && font_px > 12.0 {
                    font_px = (font_px * 0.9).max(12.0);
                    let (rw, mh) = measure_box(font_system, font_px);
                    render_w = rw;
                    measured_h = mh;
                }
            }

            let label_h = measured_h.max(min_cover_h);
            item.est_height = label_h;
            item.actual_w = render_w;
            item.pos_x = cover_left.clamp(4, (mon_w - render_w - 4).max(4));
            item.pos_y = cover_top.clamp(4, (mon_h - label_h - 4).max(4));
            resolved_fonts.push(font_px);
        } else {
            let (_, nat_w, nat_h) =
                measure_text(font_system, &item.trans, font_px, None, font_family);
            let avail_w = (mon_w - item.pos_x - 10).max(80);
            let rw = avail_w.min(item.max_width.max(nat_w as i32 + 6));
            let measured_h = if (nat_w as i32 + 6) > avail_w {
                let (_, _, wrap_h) = measure_text(
                    font_system,
                    &item.trans,
                    font_px,
                    Some((rw - 4).max(40) as f32),
                    font_family,
                );
                wrap_h as i32 + 2
            } else {
                nat_h as i32 + 2
            };
            let label_h = item.est_height.max(measured_h);
            item.est_height = label_h;
            item.actual_w = rw;
            item.pos_x = item.pos_x.clamp(4, (mon_w - rw - 4).max(4));
            let above_y = item.src_top_mon - label_h - 5;
            item.pos_y = if above_y >= 8 {
                above_y.clamp(4, (mon_h - label_h - 8).max(4))
            } else {
                (item.src_bottom_mon + 5).clamp(4, (mon_h - label_h - 8).max(4))
            };
            resolved_fonts.push(font_px);
        }
    }

    match style {
        OverlayStyle::Above => resolve_subtitle_collisions(items, mon_h, source_obstacles, false),
        OverlayStyle::Inplace => resolve_subtitle_collisions(items, mon_h, &[], true),
    }

    let mut prepared = Vec::with_capacity(items.len());
    let mut masks = Vec::with_capacity(items.len());
    for (item, font_px) in items.iter().zip(resolved_fonts.into_iter()) {
        prepared.push(PreparedOverlayItem {
            x: item.pos_x,
            y: item.pos_y,
            w: item.actual_w,
            h: item.est_height,
            font_size: font_px,
            text: item.trans.clone(),
            style,
            bg_rgba: item.bg_rgba,
        });
        masks.push(Rect::from_xywh(
            item.pos_x - scan_offset.0,
            item.pos_y - scan_offset.1,
            item.actual_w,
            item.est_height,
        ));
    }
    (prepared, masks)
}

#[cfg(target_os = "windows")]
mod win_window {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use cosmic_text::{FontSystem, SwashCache};
    use windows::core::w;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
        BLENDFUNCTION, DIB_RGB_COLORS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
        UpdateLayeredWindow, PM_REMOVE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA,
        WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    use super::{rasterize_subtitles_bgra, PreparedOverlayItem};
    use waytrans_core::{Result, WaytransError};

    pub enum WinOverlayCmd {
        Render {
            items: Vec<PreparedOverlayItem>,
            ack: SyncSender<()>,
        },
        SetVisible {
            visible: bool,
            ack: SyncSender<()>,
        },
        Shutdown,
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn present_bgra(hwnd: HWND, mon_x: i32, mon_y: i32, w: u32, h: u32, bgra: &[u8]) {
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = ptr::null_mut();
            if let Ok(dib) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                if !bits.is_null() && bgra.len() == (w as usize * h as usize * 4) {
                    ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
                }
                let old = SelectObject(mem_dc, dib.into());
                let dst = POINT { x: mon_x, y: mon_y };
                let src = POINT { x: 0, y: 0 };
                let size = SIZE {
                    cx: w as i32,
                    cy: h as i32,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    Some(screen_dc),
                    Some(&dst),
                    Some(&size),
                    Some(mem_dc),
                    Some(&src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                let _ = SelectObject(mem_dc, old);
                let _ = DeleteObject(dib.into());
            }
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
        }
    }

    pub fn spawn_overlay_thread(
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
        font_family: Option<String>,
    ) -> Result<(Sender<WinOverlayCmd>, JoinHandle<()>)> {
        let (tx, rx): (Sender<WinOverlayCmd>, Receiver<WinOverlayCmd>) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);

        let handle = thread::spawn(move || {
            let hmodule = match unsafe { GetModuleHandleW(None) } {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready_tx.send(Err(WaytransError::Overlay(format!(
                        "GetModuleHandleW failed: {e}"
                    ))));
                    return;
                }
            };
            let class_name = w!("WaytransHudOverlayClass");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: HINSTANCE(hmodule.0),
                lpszClassName: class_name,
                ..Default::default()
            };
            unsafe {
                RegisterClassW(&wc);
            }
            let ex_style: WINDOW_EX_STYLE = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let hwnd = match unsafe {
                CreateWindowExW(
                    ex_style,
                    class_name,
                    w!("waytrans-hud-overlay"),
                    WS_POPUP,
                    mon_x,
                    mon_y,
                    mon_w as i32,
                    mon_h as i32,
                    None,
                    None,
                    Some(HINSTANCE(hmodule.0)),
                    None,
                )
            } {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready_tx.send(Err(WaytransError::Overlay(format!(
                        "CreateWindowExW failed: {e}"
                    ))));
                    return;
                }
            };
            unsafe {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = ready_tx.send(Ok(()));

            let mut font_system = FontSystem::new();
            let mut swash_cache = SwashCache::new();
            let mut visible = true;
            let mut current_items: Vec<PreparedOverlayItem> = Vec::new();
            let mut msg = Default::default();

            loop {
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                match rx.recv_timeout(Duration::from_millis(16)) {
                    Ok(WinOverlayCmd::Render { items, ack }) => {
                        current_items = items;
                        let bgra = if visible {
                            rasterize_subtitles_bgra(
                                mon_w,
                                mon_h,
                                &current_items,
                                &mut font_system,
                                &mut swash_cache,
                                font_family.as_deref(),
                            )
                        } else {
                            vec![0u8; (mon_w * mon_h * 4) as usize]
                        };
                        present_bgra(hwnd, mon_x, mon_y, mon_w, mon_h, &bgra);
                        let _ = ack.send(());
                    }
                    Ok(WinOverlayCmd::SetVisible {
                        visible: v,
                        ack,
                    }) => {
                        visible = v;
                        unsafe {
                            let _ = ShowWindow(
                                hwnd,
                                if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                            );
                        }
                        if visible {
                            let bgra = rasterize_subtitles_bgra(
                                mon_w,
                                mon_h,
                                &current_items,
                                &mut font_system,
                                &mut swash_cache,
                                font_family.as_deref(),
                            );
                            present_bgra(hwnd, mon_x, mon_y, mon_w, mon_h, &bgra);
                        }
                        let _ = ack.send(());
                    }
                    Ok(WinOverlayCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        });

        match ready_rx.recv() {
            Ok(Ok(())) => Ok((tx, handle)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(WaytransError::Overlay(
                "Windows overlay thread terminated unexpectedly".into(),
            )),
        }
    }
}

/// Windows click-through layered HUD overlay (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST`
/// + `WDA_EXCLUDEFROMCAPTURE`).
pub struct WindowsOverlay {
    #[cfg(target_os = "windows")]
    tx: std::sync::mpsc::Sender<win_window::WinOverlayCmd>,
    #[cfg(target_os = "windows")]
    worker: Option<std::thread::JoinHandle<()>>,
    mon_w: i32,
    mon_h: i32,
    font_system: FontSystem,
    appearance: OverlayAppearance,
}

impl WindowsOverlay {
    pub fn new(
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
        appearance: OverlayAppearance,
    ) -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            let (tx, worker) = win_window::spawn_overlay_thread(
                mon_x,
                mon_y,
                mon_w,
                mon_h,
                appearance.font_family.clone(),
            )?;
            return Ok(Self {
                tx,
                worker: Some(worker),
                mon_w: mon_w as i32,
                mon_h: mon_h as i32,
                font_system: FontSystem::new(),
                appearance,
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (mon_x, mon_y, mon_w, mon_h, appearance);
            Err(WaytransError::Overlay(
                "WindowsOverlay requires running on Windows".into(),
            ))
        }
    }

    pub fn appearance(&self) -> &OverlayAppearance {
        &self.appearance
    }
}

impl OverlayRenderer for WindowsOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        source_obstacles: &[Rect],
        style: OverlayStyle,
        scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let (_prepared, masks) = prepare_layout_items(
            items,
            source_obstacles,
            style,
            scan_offset,
            self.mon_w,
            self.mon_h,
            &mut self.font_system,
            self.appearance.font_family.as_deref(),
        );
        #[cfg(target_os = "windows")]
        {
            let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
            let _ = self.tx.send(win_window::WinOverlayCmd::Render {
                items: _prepared,
                ack: ack_tx,
            });
            let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(400));
            return Ok(masks);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = masks;
            Err(WaytransError::Overlay(
                "WindowsOverlay requires running on Windows".into(),
            ))
        }
    }

    fn set_visible(&mut self, visible: bool) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
            let _ = self.tx.send(win_window::WinOverlayCmd::SetVisible {
                visible,
                ack: ack_tx,
            });
            let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(400));
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = visible;
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let _ = self.tx.send(win_window::WinOverlayCmd::Shutdown);
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for WindowsOverlay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rasterizes_premultiplied_bgra_for_layered_window() {
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let items = vec![PreparedOverlayItem {
            x: 16,
            y: 20,
            w: 240,
            h: 44,
            font_size: 18.0,
            text: "Hello Windows HUD".to_string(),
            style: OverlayStyle::Inplace,
            bg_rgba: Some([20, 30, 60, 240]),
        }];
        let bgra = rasterize_subtitles_bgra(320, 120, &items, &mut font_system, &mut swash_cache, None);
        assert_eq!(bgra.len(), 320 * 120 * 4);
        assert!(bgra.iter().any(|&b| b != 0));
        // Inside pill background (before text glyphs), blue channel (index 0) should exceed red (index 2),
        // and alpha must be fully opaque (255) so original text never bleeds through.
        let corner = (22 * 320 + 20) * 4;
        assert!(bgra[corner] >= bgra[corner + 2]);
        assert_eq!(bgra[corner + 3], 255);
    }

    #[test]
    fn overlay_style_flags_include_click_through_topmost_and_capture_exclusion() {
        assert_ne!(OVERLAY_EX_STYLE_MASK & 0x0008_0000, 0); // WS_EX_LAYERED
        assert_ne!(OVERLAY_EX_STYLE_MASK & 0x0000_0020, 0); // WS_EX_TRANSPARENT
        assert_ne!(OVERLAY_EX_STYLE_MASK & 0x0000_0008, 0); // WS_EX_TOPMOST
        assert_eq!(WDA_EXCLUDEFROMCAPTURE_FLAG, 0x11);
    }
}
