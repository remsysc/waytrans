use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use tiny_skia::{Pixmap, PremultipliedColorU8};
use waytrans_core::layout::{
    compute_inplace_wrap_width, inplace_bleed_x, inplace_bleed_y, resolve_subtitle_collisions,
};
#[cfg(not(target_os = "windows"))]
use waytrans_core::WaytransError;
use waytrans_core::{
    BackgroundGradient, OverlayAppearance, OverlayItem, OverlayRenderer, OverlayStyle, Rect,
    Result, TextBlockStyle,
};

/// Win32 extended window styles for click-through topmost layered overlay:
/// `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`.
pub const OVERLAY_EX_STYLE_MASK: u32 =
    0x0008_0000 | 0x0000_0020 | 0x0000_0008 | 0x0000_0080 | 0x0800_0000;
/// `WDA_EXCLUDEFROMCAPTURE` flag passed to `SetWindowDisplayAffinity`.
pub const WDA_EXCLUDEFROMCAPTURE_FLAG: u32 = 0x0000_0011;

#[derive(Clone, Debug)]
pub struct PreparedOverlayItem {
    pub bg_patch: Option<std::sync::Arc<waytrans_core::BackgroundPatch>>,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub font_size: f32,
    pub text: String,
    pub style: OverlayStyle,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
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

fn blit_background_patch(
    pixmap: &mut Pixmap,
    patch: &waytrans_core::BackgroundPatch,
    max_alpha: u8,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = patch.left.max(0);
    let y0 = patch.top.max(0);
    let x1 = (patch.left + patch.width as i32).min(pw);
    let y1 = (patch.top + patch.height as i32).min(ph);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let pixels = pixmap.pixels_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let li = (py - patch.top) as usize * patch.width as usize + (px - patch.left) as usize;
            let m = patch.mask[li];
            if m == 0 {
                continue;
            }
            let a = ((m as u32 * max_alpha as u32 + 127) / 255) as u8;
            if a == 0 {
                continue;
            }
            blend_pixel_premul(
                &mut pixels[py as usize * pw as usize + px as usize],
                patch.rgb[li * 3],
                patch.rgb[li * 3 + 1],
                patch.rgb[li * 3 + 2],
                a,
            );
        }
    }
}

fn fill_inplace_patch(
    pixmap: &mut Pixmap,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    solid_rgb: [u8; 3],
    gradient: Option<BackgroundGradient>,
    alpha: u8,
    rounded_busy: bool,
) {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(pw);
    let y1 = (y + h).min(ph);
    if x0 >= x1 || y0 >= y1 || w <= 0 || h <= 0 {
        return;
    }
    let feather = if rounded_busy { 4.0f32 } else { 2.0f32 };
    let radius = if rounded_busy {
        6.0f32.min((w.min(h) as f32) / 2.0)
    } else {
        0.0
    };
    let pixels = pixmap.pixels_mut();
    for py in y0..y1 {
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let lx = fx - x as f32;
            let ly = fy - y as f32;
            let dist = if rounded_busy {
                let qx = (lx - w as f32 / 2.0).abs() - (w as f32 / 2.0 - radius);
                let qy = (ly - h as f32 / 2.0).abs() - (h as f32 / 2.0 - radius);
                let outside = qx.max(0.0).hypot(qy.max(0.0));
                let inside = qx.max(qy).min(0.0);
                radius - outside - inside
            } else {
                lx.min(w as f32 - lx).min(ly).min(h as f32 - ly)
            };
            let cov = if dist <= 0.0 {
                0.0
            } else if dist >= feather {
                1.0
            } else {
                let t = dist / feather;
                t * t * (3.0 - 2.0 * t)
            };
            let a = (alpha as f32 * cov).round() as u8;
            if a == 0 {
                continue;
            }
            let rgb = gradient
                .map(|g| g.sample((fx - x as f32) / w as f32, (fy - y as f32) / h as f32))
                .unwrap_or(solid_rgb);
            let idx = (py as usize) * (pw as usize) + px as usize;
            blend_pixel_premul(&mut pixels[idx], rgb[0], rgb[1], rgb[2], a);
        }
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
) -> (Buffer, f32, f32, usize) {
    let line_h = (font_size * 1.22).ceil();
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
    let attrs = Attrs::new().family(family).weight(Weight::SEMIBOLD);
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
    (buf, max_w.ceil(), total_h.ceil(), line_count)
}

fn balanced_wrap_text(
    font_system: &mut FontSystem,
    text: &str,
    font_size: f32,
    max_width: f32,
    font_family: Option<&str>,
) -> String {
    if text.contains('\n') || max_width < 8.0 {
        return text.to_string();
    }
    let (_, nat_w, _, _) = measure_text(font_system, text, font_size, None, font_family);
    if nat_w <= max_width {
        return text.to_string();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 2 {
        return text.to_string();
    }
    let space_w = font_size * 0.32;
    let widths: Vec<f32> = words
        .iter()
        .map(|w| measure_text(font_system, w, font_size, None, font_family).1)
        .collect();
    let max_word = widths.iter().copied().fold(0.0_f32, f32::max);
    if max_word > max_width {
        return text.to_string();
    }
    let count_lines = |limit: f32| -> usize {
        let mut lines = 1usize;
        let mut cur = 0.0_f32;
        for &w in &widths {
            let add = if cur == 0.0 { w } else { space_w + w };
            if cur > 0.0 && cur + add > limit {
                lines += 1;
                cur = w;
            } else {
                cur += add;
            }
        }
        lines
    };
    let target = count_lines(max_width);
    if target <= 1 {
        return text.to_string();
    }
    let mut lo = max_word;
    let mut hi = max_width;
    for _ in 0..18 {
        let mid = (lo + hi) * 0.5;
        if count_lines(mid) <= target {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let limit = hi.min(max_width);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0.0_f32;
    for (word, &w) in words.iter().zip(widths.iter()) {
        let add = if cur.is_empty() { w } else { space_w + w };
        if !cur.is_empty() && cur_w + add > limit {
            lines.push(cur);
            cur = (*word).to_string();
            cur_w = w;
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
            cur_w += add;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() != target {
        return text.to_string();
    }
    for line in &lines {
        let (_, lw, _, lc) = measure_text(font_system, line, font_size, None, font_family);
        if lw > max_width || lc > 1 {
            return text.to_string();
        }
    }
    lines.join("\n")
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
    rasterize_subtitles_bgra_with_appearance(
        width,
        height,
        items,
        font_system,
        swash_cache,
        font_family,
        &OverlayAppearance::default(),
    )
}

fn rasterize_subtitles_bgra_with_appearance(
    width: u32,
    height: u32,
    items: &[PreparedOverlayItem],
    font_system: &mut FontSystem,
    swash_cache: &mut SwashCache,
    font_family: Option<&str>,
    appearance: &OverlayAppearance,
) -> Vec<u8> {
    let total = (width as usize) * (height as usize) * 4;
    if total == 0 || items.is_empty() {
        return vec![0u8; total];
    }
    let Some(mut pixmap) = Pixmap::new(width, height) else {
        return vec![0u8; total];
    };

    for item in items {
        let pad_x = if item.style == OverlayStyle::Inplace {
            4.0
        } else {
            2.0
        };
        let text_max_w = (item.w as f32 - pad_x * 2.0).max(20.0);
        let (buf, _tw, th, _) = measure_text(
            font_system,
            &item.text,
            item.font_size,
            Some(text_max_w),
            font_family,
        );

        if item.style == OverlayStyle::Inplace {
            let resolved =
                appearance.resolve_inplace_style(item.bg_rgba, item.bg_gradient, item.text_style);
            if appearance.contrast == waytrans_core::ContrastMode::Auto {
                if let Some(patch) = &item.bg_patch {
                    blit_background_patch(&mut pixmap, patch, resolved.bg_rgba[3]);
                } else {
                    fill_inplace_patch(
                        &mut pixmap,
                        item.x,
                        item.y,
                        item.w,
                        item.h,
                        [
                            resolved.bg_rgba[0],
                            resolved.bg_rgba[1],
                            resolved.bg_rgba[2],
                        ],
                        resolved.bg_gradient,
                        resolved.bg_rgba[3],
                        resolved.busy_background,
                    );
                }
            } else {
                fill_inplace_patch(
                    &mut pixmap,
                    item.x,
                    item.y,
                    item.w,
                    item.h,
                    [
                        resolved.bg_rgba[0],
                        resolved.bg_rgba[1],
                        resolved.bg_rgba[2],
                    ],
                    resolved.bg_gradient,
                    resolved.bg_rgba[3],
                    resolved.busy_background,
                );
            }
            let text_y = item.y + ((item.h as f32 - th) / 2.0).max(2.0).round() as i32;
            let centered = item
                .text_style
                .map(|s| s.centered_in_surface)
                .unwrap_or(false);
            let text_x = if centered {
                item.x + ((item.w as f32 - _tw) / 2.0).max(pad_x).round() as i32
            } else {
                item.x + pad_x as i32
            };
            if let Some([out_r, out_g, out_b, out_a]) = resolved.outline_rgba {
                if out_a > 0 {
                    let outline = TextColor::rgba(out_r, out_g, out_b, out_a);
                    for (ox, oy) in [
                        (-1, 0),
                        (1, 0),
                        (0, -1),
                        (0, 1),
                        (-1, -1),
                        (1, 1),
                        (-1, 1),
                        (1, -1),
                    ] {
                        render_text_glyphs(
                            &mut pixmap,
                            font_system,
                            swash_cache,
                            &buf,
                            text_x + ox,
                            text_y + oy,
                            outline,
                        );
                    }
                }
            }
            render_text_glyphs(
                &mut pixmap,
                font_system,
                swash_cache,
                &buf,
                text_x,
                text_y,
                TextColor::rgb(resolved.fg_rgb[0], resolved.fg_rgb[1], resolved.fg_rgb[2]),
            );
        } else {
            let tx = item.x + pad_x as i32;
            let ty = item.y;
            let outline = TextColor::rgb(0, 0, 0);
            for (ox, oy) in [
                (-1, 0),
                (1, 0),
                (0, -1),
                (0, 1),
                (-1, -1),
                (1, 1),
                (-1, 1),
                (1, -1),
            ] {
                render_text_glyphs(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    &buf,
                    tx + ox,
                    ty + oy,
                    outline,
                );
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
    let mut resolved_texts: Vec<String> = Vec::with_capacity(items.len());

    for item in items.iter_mut() {
        let mut font_px = (item.font_size.max(8) as f32 * 1.15).clamp(10.0, 96.0);
        let src_h = (item.src_bottom_mon - item.src_top_mon).max(0);
        let src_w = item.src_w.max(0);

        if style == OverlayStyle::Inplace {
            let pad_x: i32 = 4;
            let pad_y: i32 = 2;
            let cover_pad_x = inplace_bleed_x(src_h);
            let cover_pad_y = inplace_bleed_y(src_h);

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
            if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
                let is_tight_pill =
                    surf.height() <= (src_h as f32 * 2.5) as i32 && surf.bottom - surf.top >= 20;
                if is_tight_pill && surf.bottom - 1 > cover_top + 14 {
                    cover_top = cover_top.min(item.src_top_mon);
                    cover_bottom = cover_bottom.min(surf.bottom - 1).max(cover_top + 1);
                }
            }

            let base_w = (cover_right - cover_left).max(1);
            let base_h = (cover_bottom - cover_top).max(0);
            let avail_w = (mon_w - cover_left - 4).max(80);
            let mut probe = item.clone();
            probe.pos_x = cover_left;
            let col_limit =
                compute_inplace_wrap_width(&probe, avail_w, &items_snapshot, source_obstacles)
                    .min(avail_w)
                    .max(base_w.min(avail_w));
            let centered_in_surface = item
                .text_style
                .map(|s| s.centered_in_surface)
                .unwrap_or(false);
            let surf = item.text_style.and_then(|s| s.surface_rect);
            let max_room = if centered_in_surface {
                surf.map(|surf| {
                    ((surf.width() - 12).max(base_w))
                        .min(((src_w as f64 * 2.25).round() as i32).max(src_w + 260))
                        .min(mon_w - 8)
                })
                .unwrap_or(col_limit)
            } else {
                col_limit
            };
            let mut max_allowed_h = next_below_top
                .map(|nt| (nt - cover_top - 2).max(24))
                .or_else(|| Some((mon_h - cover_top - 4).max(40)));
            if let Some(surf) = item.text_style.and_then(|s| s.surface_rect) {
                if surf.height() <= (src_h as f32 * 2.5) as i32 && surf.bottom - surf.top >= 20 {
                    let pill_h = (surf.bottom - 1 - cover_top).max(20);
                    max_allowed_h = Some(max_allowed_h.map(|mh| mh.min(pill_h)).unwrap_or(pill_h));
                }
            }

            let inner_base = (base_w - pad_x * 2).max(8);
            let inner_grow = (max_room - pad_x * 2).max(inner_base);
            let fit_at = |fs: &mut FontSystem, fpx: f32, inner_w: i32| -> (String, i32) {
                let wrapped = balanced_wrap_text(fs, &item.trans, fpx, inner_w as f32, font_family);
                let (_, _, th, _) =
                    measure_text(fs, &wrapped, fpx, Some(inner_w as f32), font_family);
                (wrapped, th as i32 + pad_y * 2)
            };

            let mut wrap_w = base_w;
            let (mut wrapped_text, mut measured_h) = fit_at(font_system, font_px, inner_base);
            let is_centered = item
                .text_style
                .map(|s| s.centered_in_surface)
                .unwrap_or(false);
            if is_centered {
                let (_, natural_w, _, lines) =
                    measure_text(font_system, &item.trans, font_px, None, font_family);
                let natural_w = natural_w as i32;
                if lines <= 1 && natural_w <= inner_grow {
                    wrapped_text = item.trans.clone();
                    measured_h = measure_text(
                        font_system,
                        &wrapped_text,
                        font_px,
                        Some(inner_grow as f32),
                        font_family,
                    )
                    .2 as i32
                        + pad_y * 2;
                    wrap_w = (natural_w + pad_x * 2).max(base_w).min(max_room);
                }
            } else if src_h as f32 <= font_px * 2.4 && !item.trans.contains('\n') {
                let orig_font_px = font_px;
                let min_single_line_px = (orig_font_px * 0.72).max(13.0);
                let mut try_px = orig_font_px;
                loop {
                    let (_, natural_w, natural_h, lines) =
                        measure_text(font_system, &item.trans, try_px, None, font_family);
                    let candidate_h = natural_h as i32 + pad_y * 2;
                    let fits_max_h = max_allowed_h.map(|mh| candidate_h <= mh).unwrap_or(true);
                    if lines <= 1 && natural_w as i32 <= inner_grow && fits_max_h {
                        font_px = try_px;
                        wrapped_text = item.trans.clone();
                        measured_h = candidate_h;
                        wrap_w = (natural_w as i32 + pad_x * 2).max(base_w).min(col_limit);
                        break;
                    }
                    if try_px <= min_single_line_px + 0.25 {
                        break;
                    }
                    try_px = (try_px * 0.92).max(min_single_line_px);
                }
            }
            if base_h > 0 && wrap_w == base_w {
                while measured_h > base_h && font_px > 14.0 {
                    font_px = (font_px * 0.9).max(14.0);
                    let (wt, mh) = fit_at(font_system, font_px, inner_base);
                    wrapped_text = wt;
                    measured_h = mh;
                }
                if measured_h > base_h && inner_grow > inner_base {
                    let (wt, mh) = fit_at(font_system, font_px, inner_grow);
                    if mh < measured_h {
                        wrapped_text = wt;
                        wrap_w = max_room;
                    }
                }
            }
            if let Some(max_h) = max_allowed_h {
                let active_inner = (wrap_w - pad_x * 2).max(8);
                while measured_h > max_h && font_px > 12.0 {
                    font_px = (font_px * 0.9).max(12.0);
                    let (wt, mh) = fit_at(font_system, font_px, active_inner);
                    wrapped_text = wt;
                    measured_h = mh;
                }
                if measured_h > max_h && inner_grow > active_inner {
                    let (wt, mh) = fit_at(font_system, font_px, inner_grow);
                    if mh < measured_h {
                        wrapped_text = wt;
                        wrap_w = max_room;
                    }
                }
            }

            let (_, actual_tw, actual_th, _) = measure_text(
                font_system,
                &wrapped_text,
                font_px,
                Some((wrap_w - pad_x * 2).max(8) as f32),
                font_family,
            );
            let mut render_w = (actual_tw.ceil() as i32 + pad_x * 2)
                .max(base_w)
                .min(max_room);
            let mut label_h = (actual_th.ceil() as i32 + pad_y * 2).max(base_h);
            if let Some(max_h) = max_allowed_h {
                label_h = label_h.min(max_h);
            }
            let centered_left = if centered_in_surface {
                if let Some(surf) = surf {
                    let centered_x = ((surf.left + surf.right - render_w) / 2).clamp(
                        surf.left + 2,
                        (surf.right - 2 - render_w).max(surf.left + 2),
                    );
                    let src_left = item.src_left_mon - 2;
                    let src_right = item.src_left_mon + src_w + 2;
                    if centered_x > src_left || centered_x + render_w < src_right {
                        let left = centered_x.min(src_left);
                        let right = (centered_x + render_w).max(src_right);
                        render_w = (right - left).min(max_room);
                        Some(left)
                    } else {
                        Some(centered_x)
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(surf) = surf {
                let is_tight_pill =
                    surf.height() <= (src_h as f32 * 2.5) as i32 && surf.bottom - surf.top >= 20;
                if is_tight_pill {
                    cover_top = cover_top.min(item.src_top_mon);
                    label_h = label_h.min((surf.bottom - 1 - cover_top).max(20));
                }
            }
            item.est_height = label_h;
            item.actual_w = render_w;
            item.pos_x = centered_left
                .unwrap_or(cover_left)
                .clamp(4, (mon_w - render_w - 4).max(4));
            item.pos_y = cover_top.clamp(4, (mon_h - label_h - 4).max(4));
            resolved_fonts.push(font_px);
            resolved_texts.push(wrapped_text);
        } else {
            let (_, nat_w, nat_h, _) =
                measure_text(font_system, &item.trans, font_px, None, font_family);
            let avail_w = (mon_w - item.pos_x - 10).max(80);
            let rw = avail_w.min(item.max_width.max(nat_w as i32 + 6));
            let measured_h = if (nat_w as i32 + 6) > avail_w {
                let (_, _, wrap_h, _) = measure_text(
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
            resolved_texts.push(item.trans.clone());
        }
    }

    match style {
        OverlayStyle::Above => resolve_subtitle_collisions(items, mon_h, source_obstacles, false),
        OverlayStyle::Inplace => resolve_subtitle_collisions(items, mon_h, &[], true),
    }

    let mut prepared = Vec::with_capacity(items.len());
    let mut masks = Vec::with_capacity(items.len());
    for ((item, font_px), text) in items
        .iter()
        .zip(resolved_fonts.into_iter())
        .zip(resolved_texts.into_iter())
    {
        prepared.push(PreparedOverlayItem {
            x: item.pos_x,
            y: item.pos_y,
            w: item.actual_w,
            h: item.est_height,
            font_size: font_px,
            text,
            style,
            bg_patch: item.bg_patch.clone(),
            bg_rgba: item.bg_rgba,
            bg_gradient: item.bg_gradient,
            text_style: item.text_style,
        });
        let mut mask = Rect::from_xywh(item.pos_x, item.pos_y, item.actual_w, item.est_height);
        if let Some(patch) = &item.bg_patch {
            mask = Rect {
                left: mask.left.min(patch.left),
                top: mask.top.min(patch.top),
                right: mask.right.max(patch.left + patch.width as i32),
                bottom: mask.bottom.max(patch.top + patch.height as i32),
            };
        }
        masks.push(Rect {
            left: mask.left - scan_offset.0,
            top: mask.top - scan_offset.1,
            right: mask.right - scan_offset.0,
            bottom: mask.bottom - scan_offset.1,
        });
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
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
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

    use super::{rasterize_subtitles_bgra_with_appearance, PreparedOverlayItem};
    use waytrans_core::{OverlayAppearance, Result, WaytransError};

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
            if let Ok(dib) =
                CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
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
        appearance: OverlayAppearance,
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
                            rasterize_subtitles_bgra_with_appearance(
                                mon_w,
                                mon_h,
                                &current_items,
                                &mut font_system,
                                &mut swash_cache,
                                font_family.as_deref(),
                                &appearance,
                            )
                        } else {
                            vec![0u8; (mon_w * mon_h * 4) as usize]
                        };
                        present_bgra(hwnd, mon_x, mon_y, mon_w, mon_h, &bgra);
                        let _ = ack.send(());
                    }
                    Ok(WinOverlayCmd::SetVisible { visible: v, ack }) => {
                        visible = v;
                        unsafe {
                            let _ =
                                ShowWindow(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
                        }
                        if visible {
                            let bgra = rasterize_subtitles_bgra(
                                mon_w,
                                mon_h,
                                &current_items,
                                &mut font_system,
                                &mut swash_cache,
                                font_family.as_deref(),
                                &appearance,
                            );
                            present_bgra(hwnd, mon_x, mon_y, mon_w, mon_h, &bgra);
                        }
                        let _ = ack.send(());
                    }
                    Ok(WinOverlayCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        break
                    }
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
                appearance.clone(),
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
    fn tight_pill_clamps_overshooting_ocr_bottom() {
        let mut item = OverlayItem {
            pos_x: 80,
            pos_y: 70,
            font_size: 22,
            max_width: 100,
            est_height: 68,
            actual_w: 100,
            trans: "Choice label".into(),
            src_left_mon: 80,
            src_w: 100,
            src_top_mon: 70,
            src_bottom_mon: 128,
            bg_patch: None,
            bg_rgba: Some([30, 80, 180, 255]),
            bg_gradient: None,
            text_style: Some(waytrans_core::TextBlockStyle {
                bg_rgba: [30, 80, 180, 255],
                bg_gradient: None,
                fg_rgb: Some([255, 255, 255]),
                outline_rgba: None,
                surface_rect: Some(Rect {
                    left: 60,
                    top: 55,
                    right: 200,
                    bottom: 120,
                }),
                centered_in_surface: false,
                busy_background: false,
            }),
        };
        let mut font_system = FontSystem::new();
        let (prepared, _) = prepare_layout_items(
            std::slice::from_mut(&mut item),
            &[],
            OverlayStyle::Inplace,
            (0, 0),
            300,
            200,
            &mut font_system,
            None,
        );
        assert_eq!(prepared.len(), 1);
        assert!(prepared[0].y >= 56);
        assert!(prepared[0].y + prepared[0].h <= 119);
    }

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
            bg_patch: None,
            bg_rgba: Some([20, 30, 60, 240]),
            bg_gradient: None,
            text_style: None,
        }];
        let bgra =
            rasterize_subtitles_bgra(320, 120, &items, &mut font_system, &mut swash_cache, None);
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
