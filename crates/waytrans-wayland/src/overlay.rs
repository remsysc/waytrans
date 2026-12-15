use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use tiny_skia::{Color, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Transform};
use waytrans_core::layout::{compute_inplace_wrap_width, resolve_subtitle_collisions};
use waytrans_core::{
    OverlayAppearance, OverlayItem, OverlayRenderer, OverlayStyle, Rect, Result, WaytransError,
};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, QueueHandle};

enum OverlayCmd {
    Render {
        items: Vec<PreparedDraw>,
        ack: SyncSender<()>,
    },
    SetVisible {
        visible: bool,
        ack: SyncSender<()>,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreparedDraw {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub font_size: f32,
    pub text: String,
    pub style: OverlayStyle,
    pub bg_rgba: Option<[u8; 4]>,
}

struct WaylandApp {
    registry_state: RegistryState,
    output_state: OutputState,
    _compositor_state: CompositorState,
    shm: Shm,
    _layer_shell: LayerShell,
    layer: LayerSurface,
    pool: Option<SlotPool>,
    pixmap: Option<Pixmap>,
    last_dirty_rect: Option<Rect>,
    configured: bool,
    width: u32,
    height: u32,
    visible: bool,
    current_items: Vec<PreparedDraw>,
    font_system: FontSystem,
    swash_cache: SwashCache,
    appearance: OverlayAppearance,
}

fn bounding_rect(items: &[PreparedDraw], w: u32, h: u32) -> Option<Rect> {
    let pad = 4i32;
    let mut left = w as i32;
    let mut top = h as i32;
    let mut right = 0i32;
    let mut bottom = 0i32;
    for item in items {
        left = left.min(item.x - pad);
        top = top.min(item.y - pad);
        right = right.max(item.x + item.w + pad);
        bottom = bottom.max(item.y + item.h + pad);
    }
    let left = left.clamp(0, w as i32);
    let top = top.clamp(0, h as i32);
    let right = right.clamp(0, w as i32);
    let bottom = bottom.clamp(0, h as i32);
    if right > left && bottom > top {
        Some(Rect {
            left,
            top,
            right,
            bottom,
        })
    } else {
        None
    }
}

fn union_rect(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Rect {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        }),
        (Some(r), None) | (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

fn clear_pixmap_rect(pixmap: &mut Pixmap, rect: Rect) {
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;
    let x0 = rect.left.clamp(0, w) as usize;
    let y0 = rect.top.clamp(0, h) as usize;
    let x1 = rect.right.clamp(0, w) as usize;
    let y1 = rect.bottom.clamp(0, h) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = pixmap.width() as usize * 4;
    let data = pixmap.data_mut();
    for y in y0..y1 {
        let start = y * stride + x0 * 4;
        let end = y * stride + x1 * 4;
        if end <= data.len() {
            data[start..end].fill(0);
        }
    }
}

fn swap_rb_in_rect(canvas: &mut [u8], stride: usize, rect: Rect) {
    let x0 = rect.left.max(0) as usize;
    let y0 = rect.top.max(0) as usize;
    let x1 = rect.right.max(0) as usize;
    let y1 = rect.bottom.max(0) as usize;
    for y in y0..y1 {
        let row = y * stride;
        for x in x0..x1 {
            let idx = row + x * 4;
            if idx + 2 < canvas.len() {
                canvas.swap(idx, idx + 2);
            }
        }
    }
}

impl WaylandApp {
    fn draw_current(&mut self) {
        if !self.configured || self.width == 0 || self.height == 0 {
            return;
        }
        let w = self.width;
        let h = self.height;
        let stride = (w * 4) as i32;

        if self.pool.is_none() {
            if let Ok(pool) =
                SlotPool::new((w as usize * h as usize * 4 * 2) as usize, &self.shm)
            {
                self.pool = Some(pool);
            }
        }
        let Some(pool) = self.pool.as_mut() else {
            return;
        };

        let Ok((buffer, canvas)) =
            pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };

        let curr_dirty_rect = if self.visible && !self.current_items.is_empty() {
            bounding_rect(&self.current_items, w, h)
        } else {
            None
        };

        let size_changed = self
            .pixmap
            .as_ref()
            .map(|p| p.width() != w || p.height() != h)
            .unwrap_or(false);
        if size_changed {
            self.pixmap = None;
            self.last_dirty_rect = None;
        }
        let mut clear_previous = self.last_dirty_rect;
        if self.pixmap.is_none() && curr_dirty_rect.is_some() {
            if let Some(mut pixmap) = Pixmap::new(w, h) {
                pixmap.fill(Color::TRANSPARENT);
                self.pixmap = Some(pixmap);
                clear_previous = None;
            }
        }
        if let Some(ref mut pixmap) = self.pixmap {
            if let Some(prev) = clear_previous {
                clear_pixmap_rect(pixmap, prev);
            }
            if curr_dirty_rect.is_some() {
                for item in &self.current_items {
                    render_item_to_pixmap(
                        pixmap,
                        &mut self.font_system,
                        &mut self.swash_cache,
                        item,
                        &self.appearance,
                    );
                }
            }
        }

        if let (Some(dirty), Some(ref pixmap)) = (curr_dirty_rect, &self.pixmap) {
            let src = pixmap.data();
            let len = canvas.len().min(src.len());
            canvas[..len].copy_from_slice(&src[..len]);
            swap_rb_in_rect(canvas, w as usize * 4, dirty);
        } else {
            canvas.fill(0);
        }

        let surf = self.layer.wl_surface();
        if let Some(r) = union_rect(self.last_dirty_rect, curr_dirty_rect) {
            let _ = surf.damage_buffer(r.left, r.top, r.right - r.left, r.bottom - r.top);
        } else {
            let _ = surf.damage_buffer(0, 0, w as i32, h as i32);
        }
        let _ = buffer.attach_to(surf);
        surf.commit();
        self.last_dirty_rect = curr_dirty_rect;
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
    buf.set_wrap(font_system, if max_width.is_some() { Wrap::WordOrGlyph } else { Wrap::None });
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

pub fn inplace_palette(bg_rgba: Option<[u8; 4]>) -> ([u8; 4], [u8; 3]) {
    OverlayAppearance::default().resolve_inplace_palette(bg_rgba)
}

pub fn render_item_to_pixmap(
    pixmap: &mut Pixmap,
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    item: &PreparedDraw,
    appearance: &OverlayAppearance,
) {
    let pad_x = if item.style == OverlayStyle::Inplace { 10.0 } else { 2.0 };
    let text_max_w = (item.w as f32 - pad_x * 2.0).max(20.0);
    let (buf, _tw, th) = measure_text(
        font_system,
        &item.text,
        item.font_size,
        Some(text_max_w),
        appearance.font_family.as_deref(),
    );

    if item.style == OverlayStyle::Inplace {
        let ([bg_r, bg_g, bg_b, bg_a], [fg_r, fg_g, fg_b]) =
            appearance.resolve_inplace_palette(item.bg_rgba);
        fill_rounded_rect(
            pixmap,
            item.x as f32,
            item.y as f32,
            item.w as f32,
            item.h as f32,
            3.0,
            Color::from_rgba8(bg_r, bg_g, bg_b, bg_a),
        );
        let text_y = item.y + ((item.h as f32 - th) / 2.0).max(2.0).round() as i32;
        render_text_glyphs(
            pixmap,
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
        let ([fg_r, fg_g, fg_b], [out_r, out_g, out_b, out_a]) = appearance.resolve_above_colors();
        if out_a > 0 {
            let outline = TextColor::rgba(out_r, out_g, out_b, out_a);
            for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1), (-1, 1), (1, -1)] {
                render_text_glyphs(pixmap, font_system, swash_cache, &buf, tx + ox, ty + oy, outline);
            }
        }
        render_text_glyphs(
            pixmap,
            font_system,
            swash_cache,
            &buf,
            tx,
            ty,
            TextColor::rgb(fg_r, fg_g, fg_b),
        );
    }
}

/// Lay out subtitle items so `Inplace` replacement patches fully cover original text strokes
/// with outward bleed padding and cleanly fitted typography.
pub fn prepare_draw_items(
    items: &mut [OverlayItem],
    source_obstacles: &[Rect],
    style: OverlayStyle,
    scan_offset: (i32, i32),
    mon_w: i32,
    mon_h: i32,
    font_system: &mut FontSystem,
    appearance: &OverlayAppearance,
) -> (Vec<PreparedDraw>, Vec<Rect>) {
    let items_snapshot = items.to_vec();
    let font_name = appearance.font_family.as_deref();
    let mut resolved_fonts = Vec::with_capacity(items.len());

    for item in items.iter_mut() {
        let mut font_px = appearance.scaled_font_px(item.font_size);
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
                let (_, nat_w, nat_h) = measure_text(fs, &item.trans, fpx, None, font_name);
                if (nat_w as i32 + pad_x * 2) > col_limit {
                    let (_, _, wrap_h) = measure_text(
                        fs,
                        &item.trans,
                        fpx,
                        Some((col_limit - pad_x * 2).max(40) as f32),
                        font_name,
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

            // Always cover at least the entire original text height + outward bleed padding
            // so original glyph strokes never poke out above or below the replacement box.
            let label_h = measured_h.max(min_cover_h);
            item.est_height = label_h;
            item.actual_w = render_w;
            item.pos_x = cover_left.clamp(4, (mon_w - render_w - 4).max(4));
            item.pos_y = cover_top.clamp(4, (mon_h - label_h - 4).max(4));
            resolved_fonts.push(font_px);
        } else {
            let (_, nat_w, nat_h) =
                measure_text(font_system, &item.trans, font_px, None, font_name);
            let avail_w = (mon_w - item.pos_x - 10).max(80);
            let rw = avail_w.min(item.max_width.max(nat_w as i32 + 6));
            let measured_h = if (nat_w as i32 + 6) > avail_w {
                let (_, _, wrap_h) = measure_text(
                    font_system,
                    &item.trans,
                    font_px,
                    Some((rw - 4).max(40) as f32),
                    font_name,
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
        OverlayStyle::Above => {
            resolve_subtitle_collisions(items, mon_h, source_obstacles, false);
        }
        OverlayStyle::Inplace => {
            resolve_subtitle_collisions(items, mon_h, &[], true);
        }
    }

    let mut prepared = Vec::with_capacity(items.len());
    let mut masks = Vec::with_capacity(items.len());
    for (item, font_px) in items.iter().zip(resolved_fonts.into_iter()) {
        prepared.push(PreparedDraw {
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

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {}
    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {}
    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {}
    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {}
    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {}
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn update_output(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _output: wl_output::WlOutput) {}
}

impl LayerShellHandler for WaylandApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {}

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if configure.new_size.0 > 0 && configure.new_size.1 > 0 {
            if self.width != configure.new_size.0 || self.height != configure.new_size.1 {
                self.width = configure.new_size.0;
                self.height = configure.new_size.1;
                self.pool = None;
                self.pixmap = None;
                self.last_dirty_rect = None;
            }
        }
        self.configured = true;
        self.draw_current();
    }
}

impl ShmHandler for WaylandApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

delegate_compositor!(WaylandApp);
delegate_output!(WaylandApp);
delegate_shm!(WaylandApp);
delegate_layer!(WaylandApp);
delegate_registry!(WaylandApp);

/// Native Wayland `zwlr_layer_shell_v1` click-through subtitle overlay.
pub struct WaylandLayerOverlay {
    tx: Sender<OverlayCmd>,
    mon_w: i32,
    mon_h: i32,
    font_system: FontSystem,
    appearance: OverlayAppearance,
    worker: Option<JoinHandle<()>>,
}

impl WaylandLayerOverlay {
    pub fn new(mon_w: u32, mon_h: u32, appearance: OverlayAppearance) -> Result<Self> {
        let conn = Connection::connect_to_env()
            .map_err(|e| WaytransError::Overlay(format!("Wayland connection failed: {e}")))?;
        let (globals, mut event_queue) = registry_queue_init(&conn)
            .map_err(|e| WaytransError::Overlay(format!("Wayland registry init failed: {e}")))?;
        let qh = event_queue.handle();

        let compositor_state = CompositorState::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("wl_compositor unavailable: {e}")))?;
        let layer_shell = LayerShell::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("zwlr_layer_shell_v1 unavailable: {e}")))?;
        let shm = Shm::bind(&globals, &qh)
            .map_err(|e| WaytransError::Overlay(format!("wl_shm unavailable: {e}")))?;

        let surface = compositor_state.create_surface(&qh);
        // Empty input region -> 100% mouse click-through
        if let Ok(empty_region) = Region::new(&compositor_state) {
            surface.set_input_region(Some(empty_region.wl_region()));
        }

        let layer = layer_shell.create_layer_surface(
            &qh,
            surface,
            Layer::Overlay,
            Some("waytrans-hud-overlay"),
            None,
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT | Anchor::BOTTOM);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.commit();

        let mut app = WaylandApp {
            registry_state: RegistryState::new(&globals),
            output_state: OutputState::new(&globals, &qh),
            _compositor_state: compositor_state,
            shm,
            _layer_shell: layer_shell,
            layer,
            pool: None,
            pixmap: None,
            last_dirty_rect: None,
            configured: false,
            width: mon_w,
            height: mon_h,
            visible: true,
            current_items: Vec::new(),
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            appearance: appearance.clone(),
        };

        // Wait for initial configure so surface is immediately drawable
        for _ in 0..8 {
            let _ = event_queue.roundtrip(&mut app);
            if app.configured {
                break;
            }
        }

        let (tx, rx): (Sender<OverlayCmd>, Receiver<OverlayCmd>) = mpsc::channel();
        let worker = thread::spawn(move || loop {
            let _ = event_queue.dispatch_pending(&mut app);
            let _ = conn.flush();

            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(OverlayCmd::Render { items, ack }) => {
                    if app.current_items == items {
                        let _ = ack.send(());
                        continue;
                    }
                    app.current_items = items;
                    app.draw_current();
                    let _ = conn.flush();
                    let _ = event_queue.roundtrip(&mut app);
                    let _ = ack.send(());
                }
                Ok(OverlayCmd::SetVisible { visible, ack }) => {
                    if app.visible == visible {
                        let _ = ack.send(());
                        continue;
                    }
                    app.visible = visible;
                    app.draw_current();
                    let _ = conn.flush();
                    let _ = event_queue.roundtrip(&mut app);
                    let _ = ack.send(());
                }
                Ok(OverlayCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        });

        Ok(Self {
            tx,
            mon_w: mon_w as i32,
            mon_h: mon_h as i32,
            font_system: FontSystem::new(),
            appearance,
            worker: Some(worker),
        })
    }
}

impl OverlayRenderer for WaylandLayerOverlay {
    fn update_subtitles(
        &mut self,
        items: &mut [OverlayItem],
        source_obstacles: &[Rect],
        style: OverlayStyle,
        scan_offset: (i32, i32),
    ) -> Result<Vec<Rect>> {
        let (prepared, masks) = prepare_draw_items(
            items,
            source_obstacles,
            style,
            scan_offset,
            self.mon_w,
            self.mon_h,
            &mut self.font_system,
            &self.appearance,
        );

        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(OverlayCmd::Render {
            items: prepared,
            ack: ack_tx,
        });
        let _ = ack_rx.recv_timeout(Duration::from_millis(400));
        Ok(masks)
    }

    fn set_visible(&mut self, visible: bool) -> Result<()> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(OverlayCmd::SetVisible {
            visible,
            ack: ack_tx,
        });
        let _ = ack_rx.recv_timeout(Duration::from_millis(400));
        Ok(())
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(OverlayCmd::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WaylandLayerOverlay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use waytrans_core::ContrastMode;

    #[test]
    fn selects_contrasting_text_for_sampled_backgrounds() {
        assert_eq!(inplace_palette(None), ([14, 15, 22, 255], [245, 247, 255]));
        assert_eq!(
            inplace_palette(Some([240, 235, 220, 240])),
            ([240, 235, 220, 255], [18, 20, 28])
        );
        assert_eq!(
            inplace_palette(Some([20, 24, 34, 240])),
            ([20, 24, 34, 255], [245, 247, 255])
        );
    }

    #[test]
    fn inplace_replacement_completely_covers_multiline_source_without_exposing_strokes() {
        let mut font_system = FontSystem::new();
        let appearance = OverlayAppearance::default();
        let mut items = vec![
            OverlayItem {
                pos_x: 72,
                pos_y: 158,
                font_size: 20,
                max_width: 300,
                est_height: 44,
                actual_w: 300,
                trans: "Yosuke Hanamura".to_string(),
                src_left_mon: 72,
                src_w: 280,
                src_top_mon: 158,
                src_bottom_mon: 202,
                bg_rgba: Some([255, 140, 0, 255]),
            },
            // Two-line Japanese dialogue block (height = 110px) with shorter 1-line English translation
            OverlayItem {
                pos_x: 88,
                pos_y: 244,
                font_size: 22,
                max_width: 940,
                est_height: 110,
                actual_w: 940,
                trans: "That's Amagi! That was totally her—she even gave her name!".to_string(),
                src_left_mon: 88,
                src_w: 940,
                src_top_mon: 244,
                src_bottom_mon: 354,
                bg_rgba: Some([110, 96, 65, 255]),
            },
        ];

        let (prepared, _masks) = prepare_draw_items(
            &mut items,
            &[],
            OverlayStyle::Inplace,
            (0, 0),
            1280,
            720,
            &mut font_system,
            &appearance,
        );

        assert_eq!(prepared.len(), 2);
        // Speaker replacement fully covers original speaker box with outward bleed padding
        assert!(prepared[0].x <= 72 - 4);
        assert!(prepared[0].y <= 158 - 4);
        assert!(prepared[0].x + prepared[0].w >= 72 + 280 + 4);
        assert!(prepared[0].y + prepared[0].h >= 202 + 4);
        // Dialogue replacement fully covers BOTH Japanese lines (244..354) with outward bleed padding
        assert!(prepared[1].x <= 88 - 6);
        assert!(prepared[1].y <= 244 - 6);
        assert!(prepared[1].x + prepared[1].w >= 88 + 940 + 6);
        assert!(prepared[1].y + prepared[1].h >= 354 + 6);
        // Speaker and dialogue patches must never overlap each other
        assert!(prepared[0].y + prepared[0].h <= prepared[1].y);
    }

    #[test]
    fn renders_custom_appearance_and_stays_under_15ms_per_update() {
        let appearance = OverlayAppearance {
            font_family: None,
            font_scale: 1.2,
            outline_color: [16, 24, 48, 255],
            contrast: ContrastMode::High,
        };
        let mut font_system = FontSystem::new();
        let mut swash_cache = SwashCache::new();
        let items = vec![
            PreparedDraw {
                x: 120,
                y: 820,
                w: 760,
                h: 64,
                font_size: appearance.scaled_font_px(20),
                text: "We should head back before sunset.".to_string(),
                style: OverlayStyle::Inplace,
                bg_rgba: Some([118, 120, 124, 240]),
            },
            PreparedDraw {
                x: 120,
                y: 740,
                w: 520,
                h: 48,
                font_size: appearance.scaled_font_px(18),
                text: "Let's check the courtyard first.".to_string(),
                style: OverlayStyle::Above,
                bg_rgba: None,
            },
        ];

        // Warm up font cache on first call, then measure steady-state rasterization.
        let mut warmup = Pixmap::new(1920, 1080).unwrap();
        for item in &items {
            render_item_to_pixmap(&mut warmup, &mut font_system, &mut swash_cache, item, &appearance);
        }

        let mut pixmap = Pixmap::new(1920, 1080).unwrap();
        let start = Instant::now();
        for item in &items {
            render_item_to_pixmap(&mut pixmap, &mut font_system, &mut swash_cache, item, &appearance);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        assert!(
            pixmap.data().iter().any(|&b| b != 0),
            "rasterization should draw visible subtitle pixels"
        );
        assert!(
            elapsed_ms < 15.0,
            "overlay rasterization took {elapsed_ms:.2} ms (budget < 15 ms)"
        );
    }
}
