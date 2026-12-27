use crate::types::{Frame, Rect};

#[derive(Debug, Clone)]
pub struct PreprocessedImage {
    pub width: u32,
    pub height: u32,
    /// Binarized grayscale image: 0 = foreground stroke, 255 = white background.
    pub pixels: Vec<u8>,
    pub coord_scale: f64,
}

fn erase_rect(buf: &mut [u8], w: usize, h: usize, rect: Rect, scale: f64, fill: u8) {
    let x1 = ((rect.left as f64 * scale) as i32 - 2).clamp(0, w as i32) as usize;
    let y1 = ((rect.top as f64 * scale) as i32 - 2).clamp(0, h as i32) as usize;
    let x2 = ((rect.right as f64 * scale) as i32 + 2).clamp(0, w as i32) as usize;
    let y2 = ((rect.bottom as f64 * scale) as i32 + 2).clamp(0, h as i32) as usize;
    for y in y1..y2 {
        let row = &mut buf[y * w..y * w + w];
        row[x1..x2].fill(fill);
    }
}

fn local_median_background_u8(
    src: &[u8],
    w: usize,
    h: usize,
    block: usize,
    stride: usize,
) -> Vec<u8> {
    if w == 0 || h == 0 || src.len() < w * h {
        return Vec::new();
    }
    let block = block.max(1);
    let stride = stride.max(1);
    let grid_w = w.div_ceil(stride);
    let grid_h = h.div_ceil(stride);
    let mut grid = vec![0u8; grid_w * grid_h];
    let mut hist = [0u32; 256];

    for gy in 0..grid_h {
        let center_y = gy * stride + stride / 2;
        let mut y0 = center_y.saturating_sub(block / 2);
        if y0 + block > h {
            y0 = h.saturating_sub(block);
        }
        let y1 = (y0 + block).min(h);
        for gx in 0..grid_w {
            let center_x = gx * stride + stride / 2;
            let mut x0 = center_x.saturating_sub(block / 2);
            if x0 + block > w {
                x0 = w.saturating_sub(block);
            }
            let x1 = (x0 + block).min(w);

            hist.fill(0);
            let mut count = 0u32;
            for y in y0..y1 {
                let row = &src[y * w + x0..y * w + x1];
                for &v in row {
                    hist[v as usize] += 1;
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }
            let target = count / 2;
            let mut acc = 0u32;
            let mut median = 0u8;
            for (v, &c) in hist.iter().enumerate() {
                acc += c;
                if acc > target {
                    median = v as u8;
                    break;
                }
            }
            grid[gy * grid_w + gx] = median;
        }
    }

    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let gy = (y / stride).min(grid_h - 1);
        for x in 0..w {
            let gx = (x / stride).min(grid_w - 1);
            out[y * w + x] = grid[gy * grid_w + gx];
        }
    }
    out
}

fn box_blur_u8(src: &[u8], w: usize, h: usize, radius: usize) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let stride = w + 1;
    let mut integral = vec![0u64; (h + 1) * stride];
    for y in 0..h {
        let mut row_sum = 0u64;
        let src_row = &src[y * w..(y + 1) * w];
        let prev_row = y * stride;
        let curr_row = (y + 1) * stride;
        for x in 0..w {
            row_sum += src_row[x] as u64;
            integral[curr_row + x + 1] = integral[prev_row + x + 1] + row_sum;
        }
    }

    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(radius);
        let y1 = (y + radius + 1).min(h);
        let row_out = &mut out[y * w..(y + 1) * w];
        for x in 0..w {
            let x0 = x.saturating_sub(radius);
            let x1 = (x + radius + 1).min(w);
            let area = ((y1 - y0) * (x1 - x0)) as u64;
            let sum = integral[y1 * stride + x1] + integral[y0 * stride + x0]
                - integral[y0 * stride + x1]
                - integral[y1 * stride + x0];
            row_out[x] = (sum / area.max(1)) as u8;
        }
    }
    out
}

fn dilate_mask_radius3(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut horiz = vec![0u8; w * h];
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let mut count = 0usize;
        let mut add = 0usize;
        let mut rem = 0usize;
        for x in 0..w {
            let hi = (x + 4).min(w);
            while add < hi {
                count += (row[add] != 0) as usize;
                add += 1;
            }
            let lo = x.saturating_sub(3);
            while rem < lo {
                count -= (row[rem] != 0) as usize;
                rem += 1;
            }
            if count > 0 {
                horiz[y * w + x] = 1;
            }
        }
    }
    let mut out = vec![0u8; w * h];
    for x in 0..w {
        let mut count = 0usize;
        let mut add = 0usize;
        let mut rem = 0usize;
        for y in 0..h {
            let hi = (y + 4).min(h);
            while add < hi {
                count += (horiz[add * w + x] != 0) as usize;
                add += 1;
            }
            let lo = y.saturating_sub(3);
            while rem < lo {
                count -= (horiz[rem * w + x] != 0) as usize;
                rem += 1;
            }
            if count > 0 {
                out[y * w + x] = 1;
            }
        }
    }
    out
}

/// Build a `gw x gh` grid where each cell stores the fraction of bright pixels in its
/// 16x4 source block scaled to `0..=255`. Unlike a min-filtered grayscale grid, dense dark
/// glyph strokes inside a bright pill only lower the fraction instead of zeroing the cell,
/// so the pill band remains detectable even when most of its width is covered by text.
fn bright_fraction_grid(
    gray: &[u8],
    w: usize,
    h: usize,
    gw: usize,
    gh: usize,
    bright_luma: u8,
) -> Vec<u8> {
    let mut out = vec![0u8; gw * gh];
    for gy in 0..gh {
        let y1 = gy * 4;
        let y2 = (y1 + 4).min(h);
        if y1 >= y2 {
            continue;
        }
        for gx in 0..gw {
            let x1 = gx * 16;
            let x2 = (x1 + 16).min(w);
            if x1 >= x2 {
                continue;
            }
            let mut bright = 0usize;
            let mut total = 0usize;
            for y in y1..y2 {
                let row = &gray[y * w..y * w + w];
                for x in x1..x2 {
                    total += 1;
                    if row[x] >= bright_luma {
                        bright += 1;
                    }
                }
            }
            if total > 0 {
                out[gy * gw + gx] = ((bright * 255 + total / 2) / total) as u8;
            }
        }
    }
    out
}

fn max_filter_3x3(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(h - 1);
        for x in 0..w {
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(w - 1);
            let mut m = 0u8;
            for ny in y0..=y1 {
                for nx in x0..=x1 {
                    let v = src[ny * w + nx];
                    if v > m {
                        m = v;
                    }
                }
            }
            out[y * w + x] = m;
        }
    }
    out
}

fn resize_gray_bilinear(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return vec![0; dw * dh];
    }
    let mut out = vec![0u8; dw * dh];
    let scale_x = sw as f64 / dw as f64;
    let scale_y = sh as f64 / dh as f64;
    for dy in 0..dh {
        let fy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f64;
        for dx in 0..dw {
            let fx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f64;

            let p00 = src[y0 * sw + x0] as f64;
            let p10 = src[y0 * sw + x1] as f64;
            let p01 = src[y1 * sw + x0] as f64;
            let p11 = src[y1 * sw + x1] as f64;
            let top = p00 * (1.0 - wx) + p10 * wx;
            let bot = p01 * (1.0 - wx) + p11 * wx;
            out[dy * dw + dx] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn find_horizontal_runs(
    grid: &[u8],
    gw: usize,
    gh: usize,
    pixel_threshold: u8,
    min_cols: usize,
    max_gap: usize,
) -> Vec<(usize, usize, usize)> {
    let mut runs = Vec::new();
    for gy in 0..gh {
        let row = &grid[gy * gw..(gy + 1) * gw];
        let bright_total = row.iter().filter(|&&v| v > pixel_threshold).count();
        if bright_total < min_cols {
            continue;
        }
        let mut seg_start: Option<usize> = None;
        let mut seg_end: usize = 0;
        let mut gap = 0usize;

        let finish = |start: usize, end: usize, runs: &mut Vec<(usize, usize, usize)>| {
            let bright_cols = (start..=end).filter(|&gx| row[gx] > pixel_threshold).count();
            if bright_cols >= min_cols {
                runs.push((gy, start, end));
            }
        };

        for (gx, &val) in row.iter().enumerate() {
            if val > pixel_threshold {
                if seg_start.is_none() {
                    seg_start = Some(gx);
                }
                seg_end = gx;
                gap = 0;
            } else if seg_start.is_some() {
                gap += 1;
                if gap > max_gap {
                    if let Some(start) = seg_start.take() {
                        finish(start, seg_end, &mut runs);
                    }
                    gap = 0;
                }
            }
        }
        if let Some(start) = seg_start {
            finish(start, seg_end, &mut runs);
        }
    }
    runs
}

/// Binarize game/UI text (both bright-on-dark and dark-on-light) while erasing active
/// subtitle rectangles (`mask_rects`) into pure white (255).
pub fn preprocess_frame(frame: &Frame, mask_rects: &[Rect]) -> PreprocessedImage {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 || frame.rgb.len() < w * h * 3 {
        return PreprocessedImage {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            coord_scale: 1.0,
        };
    }

    let (coord_scale, w_s, h_s) = if w > 500 && h > 90 {
        let scale = 0.75_f64.min(1440.0 / (w.max(h) as f64));
        let sw = ((w as f64 * scale) as usize).max(32);
        let sh = ((h as f64 * scale) as usize).max(20);
        (scale, sw, sh)
    } else {
        (1.0, w, h)
    };

    let n = w_s * h_s;
    let mut gray = vec![0u8; n];
    let mut max_rgb = vec![0u8; n];
    let mut min_rgb = vec![0u8; n];
    let mut orange_mask = vec![0u8; n];
    let mut has_orange = false;

    if w_s == w && h_s == h {
        for i in 0..n {
            let sidx = i * 3;
            let r = frame.rgb[sidx];
            let g = frame.rgb[sidx + 1];
            let b = frame.rgb[sidx + 2];
            gray[i] =
                ((299u32 * r as u32 + 587u32 * g as u32 + 114u32 * b as u32 + 500) / 1000) as u8;
            max_rgb[i] = r.max(g).max(b);
            min_rgb[i] = r.min(g).min(b);
            if r > 200 && g > 105 && g < 185 && b < 60 {
                orange_mask[i] = 255;
                has_orange = true;
            }
        }
    } else {
        // Bilinear RGB downsampling preserves thin kanji strokes far better than nearest-neighbor.
        let scale_x = w as f64 / w_s as f64;
        let scale_y = h as f64 / h_s as f64;
        for dy in 0..h_s {
            let fy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, (h - 1) as f64);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(h - 1);
            let wy = fy - y0 as f64;
            let inv_wy = 1.0 - wy;
            for dx in 0..w_s {
                let fx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, (w - 1) as f64);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(w - 1);
                let wx = fx - x0 as f64;
                let inv_wx = 1.0 - wx;

                let w00 = inv_wx * inv_wy;
                let w10 = wx * inv_wy;
                let w01 = inv_wx * wy;
                let w11 = wx * wy;

                let i00 = (y0 * w + x0) * 3;
                let i10 = (y0 * w + x1) * 3;
                let i01 = (y1 * w + x0) * 3;
                let i11 = (y1 * w + x1) * 3;

                let r = (frame.rgb[i00] as f64 * w00
                    + frame.rgb[i10] as f64 * w10
                    + frame.rgb[i01] as f64 * w01
                    + frame.rgb[i11] as f64 * w11)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let g = (frame.rgb[i00 + 1] as f64 * w00
                    + frame.rgb[i10 + 1] as f64 * w10
                    + frame.rgb[i01 + 1] as f64 * w01
                    + frame.rgb[i11 + 1] as f64 * w11)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                let b = (frame.rgb[i00 + 2] as f64 * w00
                    + frame.rgb[i10 + 2] as f64 * w10
                    + frame.rgb[i01 + 2] as f64 * w01
                    + frame.rgb[i11 + 2] as f64 * w11)
                    .round()
                    .clamp(0.0, 255.0) as u8;

                let di = dy * w_s + dx;
                gray[di] = ((299u32 * r as u32 + 587u32 * g as u32 + 114u32 * b as u32 + 500)
                    / 1000) as u8;
                max_rgb[di] = r.max(g).max(b);
                min_rgb[di] = r.min(g).min(b);
                if r > 200 && g > 105 && g < 185 && b < 60 {
                    orange_mask[di] = 255;
                    has_orange = true;
                }
            }
        }
    }

    let mut raw_gray = gray.clone();
    let gw = (w_s / 16).max(1);
    let gh = (h_s / 4).max(1);

    // A dense highlighted choice pill is mostly bright background with dark glyph strokes.
    // Per-cell bright fraction keeps the band detectable even when strokes lower a min-filtered
    // grid below threshold, while thin light text on dark panels stays below ~0.35.
    let pill_grid = bright_fraction_grid(&gray, w_s, h_s, gw, gh, 200);
    let pill_rows: Vec<(usize, usize, usize)> = find_horizontal_runs(
        &pill_grid,
        gw,
        gh,
        89,
        ((gw as f64 * 0.14) as usize).max(10),
        4,
    )
    .into_iter()
    .filter(|&(gy, start, end)| {
        let row = &pill_grid[gy * gw..(gy + 1) * gw];
        let span = end - start + 1;
        let sum: usize = row[start..=end].iter().map(|&v| v as usize).sum();
        // A highlighted pill is mostly bright background. Dense bright glyphs on a dark
        // panel can also cross the per-cell threshold, but their row average stays low.
        sum >= span * 110
    })
    .collect();

    let orange_rows = if has_orange {
        let mid_w = (w_s / 4).max(gw);
        let mid_h = (h_s / 2).max(gh);
        let og_mid = resize_gray_bilinear(&orange_mask, w_s, h_s, mid_w, mid_h);
        let og_max = max_filter_3x3(&og_mid, mid_w, mid_h);
        let og_grid = resize_gray_bilinear(&og_max, mid_w, mid_h, gw, gh);
        find_horizontal_runs(
            &og_grid,
            gw,
            gh,
            220,
            ((gw as f64 * 0.15) as usize).max(10),
            2,
        )
    } else {
        Vec::new()
    };

    for &rect in mask_rects {
        erase_rect(&mut gray, w_s, h_s, rect, coord_scale, 90);
        erase_rect(&mut max_rgb, w_s, h_s, rect, coord_scale, 90);
        erase_rect(&mut min_rgb, w_s, h_s, rect, coord_scale, 90);
        erase_rect(&mut raw_gray, w_s, h_s, rect, coord_scale, 255);
    }

    let local_bg = box_blur_u8(&gray, w_s, h_s, 24);
    let local_bg_median = local_median_background_u8(&gray, w_s, h_s, 48, 24);
    let local_max_bg = box_blur_u8(&max_rgb, w_s, h_s, 24);
    let local_min_bg = box_blur_u8(&min_rgb, w_s, h_s, 24);

    let mut light_mask = vec![0u8; n];
    for i in 0..n {
        let max_diff = max_rgb[i] as i16 - local_max_bg[i] as i16;
        let gray_diff = gray[i] as i16 - local_bg[i] as i16;
        let min_diff = min_rgb[i] as i16 - local_min_bg[i] as i16;
        let local_chroma = local_max_bg[i] as i16 - local_min_bg[i] as i16;
        let saturated_bg_white = local_max_bg[i] >= 170
            && local_chroma >= 50
            && min_rgb[i] >= 185
            && min_diff > 42
            && gray_diff > 34;
        let light_outside = (max_diff > 24 && max_rgb[i] > 110 && local_bg[i] < 180)
            || saturated_bg_white;
        if light_outside {
            light_mask[i] = 1;
        }
    }
    let near_light = dilate_mask_radius3(&light_mask, w_s, h_s);

    let mut bw = vec![255u8; n];
    for i in 0..n {
        let dark_inside = (local_bg_median[i] as i16 - gray[i] as i16) > 28
            && local_bg_median[i] > 160
            && gray[i] < 145;
        let near_chromatic_light =
            near_light[i] != 0 && local_max_bg[i] as i16 - local_bg[i] as i16 > 24;
        if light_mask[i] != 0 || (dark_inside && !near_chromatic_light) {
            bw[i] = 0;
        }
    }

    if !pill_rows.is_empty() {
        let mut bands: Vec<Vec<(usize, usize, usize)>> = Vec::new();
        for row in pill_rows {
            let mut placed = false;
            for band in bands.iter_mut() {
                if let Some(prev) = band.last() {
                    if row.0 <= prev.0 + 2 && row.1 <= prev.2 && prev.1 <= row.2 {
                        band.push(row);
                        placed = true;
                        break;
                    }
                }
            }
            if !placed {
                bands.push(vec![row]);
            }
        }
        for band in bands {
            let min_gy = band.iter().map(|r| r.0).min().unwrap_or(0);
            let max_gy = band.iter().map(|r| r.0).max().unwrap_or(0);
            let min_gx = band.iter().map(|r| r.1).min().unwrap_or(0);
            let mut max_gxs: Vec<usize> = band.iter().map(|r| r.2).collect();
            max_gxs.sort_unstable();
            let max_gx = max_gxs[max_gxs.len() / 2];
            let mut px1 = (min_gx * 16 + 4).min(w_s);
            let inset_y = if (max_gy - min_gy + 1) * 4 <= 64 {
                2
            } else {
                6
            };
            let mut py1 = (min_gy * 4 + inset_y).min(h_s);
            let mut px2 = ((max_gx + 1) * 16).saturating_sub(4).min(w_s);
            let mut py2 = ((max_gy + 1) * 4).saturating_sub(inset_y).min(h_s);
            let band_h = py2.saturating_sub(py1);
            if band_h < 24 || band_h > 96 || px2 <= px1 {
                continue;
            }

            // Expand horizontally across dark glyph columns, stopping at the true outer edges
            // of the bright white pill.
            let min_white_rows = (band_h / 5).max(3);
            let col_has_pill_white = |x: usize, y1: usize, y2: usize| -> bool {
                let mut white = 0usize;
                for y in y1..y2 {
                    if raw_gray[y * w_s + x] >= 205 {
                        white += 1;
                        if white >= min_white_rows {
                            return true;
                        }
                    }
                }
                false
            };
            while px1 > 0 && col_has_pill_white(px1 - 1, py1, py2) {
                px1 -= 1;
            }
            while px2 < w_s && col_has_pill_white(px2, py1, py2) {
                px2 += 1;
            }
            // Trim 2px rounded-border AA fringe after reaching the true pill edges.
            if px2 > px1 + 8 {
                px1 += 2;
                px2 -= 2;
            }

            // Expand vertically by up to 6px if tall glyphs eroded top/bottom pill rows.
            let span_w = px2.saturating_sub(px1);
            if span_w > 0 {
                let min_white_cols = (span_w * 45) / 100;
                let row_is_pill_white = |y: usize| -> bool {
                    let mut white = 0usize;
                    for x in px1..px2 {
                        if raw_gray[y * w_s + x] >= 205 {
                            white += 1;
                        }
                    }
                    white >= min_white_cols
                };
                for _ in 0..6 {
                    if py1 > 0 && row_is_pill_white(py1 - 1) {
                        py1 -= 1;
                    } else {
                        break;
                    }
                }
                for _ in 0..6 {
                    if py2 < h_s && row_is_pill_white(py2) {
                        py2 += 1;
                    } else {
                        break;
                    }
                }
            }

            let cy1 = py1.saturating_sub(8);
            let cy2 = (py2 + 6).min(h_s);
            let cx1 = px1.saturating_sub(16);
            let cx2 = (px2 + 16).min(w_s);
            for y in cy1..cy2 {
                bw[y * w_s + cx1..y * w_s + cx2].fill(255);
            }
            for y in py1..py2 {
                let row_off = y * w_s;
                let mut rx1 = px1;
                while rx1 < px2 && raw_gray[row_off + rx1] < 185 {
                    rx1 += 1;
                }
                let mut rx2 = px2;
                while rx2 > rx1 && raw_gray[row_off + rx2 - 1] < 185 {
                    rx2 -= 1;
                }
                if rx2 <= rx1 + 4 {
                    continue;
                }
                let inner_x1 = rx1 + 2;
                let inner_x2 = rx2 - 2;
                for x in inner_x1..inner_x2 {
                    bw[row_off + x] = if raw_gray[row_off + x] < 165 { 0 } else { 255 };
                }
            }
        }
    }

    if !orange_rows.is_empty() {
        let min_gy = orange_rows.iter().map(|r| r.0).min().unwrap_or(0);
        let max_gy = orange_rows.iter().map(|r| r.0).max().unwrap_or(0);
        let min_gx = orange_rows.iter().map(|r| r.1).min().unwrap_or(0);
        let max_gx = orange_rows.iter().map(|r| r.2).max().unwrap_or(0);

        let band_y1 = (min_gy * 4).saturating_sub(8);
        let band_y2 = ((max_gy + 1) * 4 + 8).min(h_s);
        let cx1 = (min_gx * 16).saturating_sub(16);
        let cx2 = ((max_gx + 1) * 16 + 16).min(w_s);

        // Compute per-column orange banner top/bottom bounds so tilted banners never
        // clip white dialogue lines sitting below the higher side of the banner.
        let mut raw_top = vec![usize::MAX; w_s];
        let mut raw_bot = vec![0usize; w_s];
        for x in cx1..cx2 {
            let mut t = usize::MAX;
            let mut b = 0usize;
            for y in band_y1..band_y2 {
                if orange_mask[y * w_s + x] > 0 {
                    if t == usize::MAX {
                        t = y;
                    }
                    b = y;
                }
            }
            raw_top[x] = t;
            raw_bot[x] = b;
        }

        let ox1 = (min_gx * 16 + 12).min(w_s);
        let ox2 = (ox1 + ((w_s as f64 * 0.30) as usize).max(350)).min(w_s);

        for x in cx1..cx2 {
            // Smooth bounds horizontally across dark glyph gaps inside the orange banner.
            let win_l = x.saturating_sub(14).max(cx1);
            let win_r = (x + 15).min(cx2);
            let mut top_vals = Vec::with_capacity(30);
            let mut bot_vals = Vec::with_capacity(30);
            for nx in win_l..win_r {
                if raw_top[nx] != usize::MAX && raw_bot[nx] >= raw_top[nx] {
                    top_vals.push(raw_top[nx]);
                    bot_vals.push(raw_bot[nx]);
                }
            }
            if top_vals.is_empty() {
                continue;
            }
            top_vals.sort_unstable();
            bot_vals.sort_unstable();
            let ot = top_vals[top_vals.len() / 2];
            let ob = bot_vals[bot_vals.len() / 2];

            // Clear yellow/orange decorative trim above and inside this column's banner only.
            let col_cy1 = ot.saturating_sub(42);
            let col_cy2 = (ob + 2).min(h_s);
            for y in col_cy1..col_cy2 {
                bw[y * w_s + x] = 255;
            }

            if x >= ox1 && x < ox2 {
                let text_y1 = (ot + 4).min(h_s);
                let text_y2 = ob.saturating_sub(2).min(h_s);
                if text_y2 > text_y1 {
                    for y in text_y1..text_y2 {
                        bw[y * w_s + x] = if raw_gray[y * w_s + x] < 120 { 0 } else { 255 };
                    }
                }
            }
        }
    }

    for &rect in mask_rects {
        erase_rect(&mut bw, w_s, h_s, rect, coord_scale, 255);
    }

    PreprocessedImage {
        width: w_s as u32,
        height: h_s as u32,
        pixels: bw,
        coord_scale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_rect(f: &mut Frame, x1: usize, y1: usize, x2: usize, y2: usize, rgb: [u8; 3]) {
        for y in y1..y2.min(f.height as usize) {
            for x in x1..x2.min(f.width as usize) {
                let idx = (y * f.width as usize + x) * 3;
                f.rgb[idx] = rgb[0];
                f.rgb[idx + 1] = rgb[1];
                f.rgb[idx + 2] = rgb[2];
            }
        }
    }

    #[test]
    fn preserves_colored_and_dark_on_light_text_and_erases_masks() {
        let mut f = Frame::new(1280, 720, vec![0u8; 1280 * 720 * 3]);
        fill_rect(&mut f, 0, 0, 1280, 720, [25, 25, 30]);
        // Colored blue text bar on dark bg
        fill_rect(&mut f, 100, 120, 220, 145, [60, 110, 255]);
        // Light card with dark text strokes
        fill_rect(&mut f, 100, 250, 360, 340, [225, 225, 220]);
        fill_rect(&mut f, 130, 280, 280, 286, [30, 30, 35]);
        // Masked white subtitle
        fill_rect(&mut f, 100, 400, 350, 430, [255, 255, 255]);

        let out = preprocess_frame(&f, &[Rect::from_xywh(100, 400, 250, 30)]);
        assert!((out.coord_scale - 0.75).abs() < 1e-6);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(px(150, 132), 0);
        assert_eq!(px(180, 283), 0);
        assert_eq!(px(200, 415), 255);
    }

    #[test]
    fn preserves_white_glyphs_in_a_saturated_pill_between_light_pills() {
        let mut f = Frame::new(800, 300, vec![20; 800 * 300 * 3]);
        fill_rect(&mut f, 80, 35, 720, 75, [245, 245, 245]);
        fill_rect(&mut f, 80, 85, 720, 125, [230, 35, 150]);
        fill_rect(&mut f, 220, 98, 580, 103, [255, 255, 255]);
        fill_rect(&mut f, 80, 145, 720, 185, [245, 245, 245]);
        fill_rect(&mut f, 80, 128, 720, 142, [130, 70, 110]);

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(px(400, 100), 0);
        assert_eq!(px(400, 135), 255);
    }

    #[test]
    fn dark_button_against_bright_sky_has_no_black_interior_halo() {
        let mut f = Frame::new(800, 300, vec![0; 800 * 300 * 3]);
        fill_rect(&mut f, 0, 0, 800, 300, [100, 180, 230]);
        fill_rect(&mut f, 220, 90, 580, 190, [12, 24, 62]);
        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(px(223, 140), 255);
        assert_eq!(px(240, 140), 255);
    }

    #[test]
    fn tilted_orange_banner_does_not_erase_dialogue_line_below_left_side() {
        let mut f = Frame::new(1140, 420, vec![0u8; 1140 * 420 * 3]);
        // Dark room top + olive dialogue box bottom
        fill_rect(&mut f, 0, 0, 1140, 210, [20, 18, 12]);
        fill_rect(&mut f, 0, 210, 1140, 420, [112, 97, 68]);

        // Tilted orange speaker banner: y=130..208 on left, tilting down to y=185..263 on right
        for x in 40..1130 {
            let slope = ((x - 40) as f64 / 1090.0 * 55.0) as usize;
            for y in (130 + slope)..(208 + slope) {
                let idx = (y * 1140 + x) * 3;
                f.rgb[idx] = 250;
                f.rgb[idx + 1] = 148;
                f.rgb[idx + 2] = 5;
            }
        }
        // Dark speaker glyph stroke inside left orange banner
        fill_rect(&mut f, 90, 155, 190, 185, [30, 25, 20]);
        // White Line 1 dialogue stroke right below left side of orange banner (y=232..262)
        // Note: on the right side, the tilted orange banner extends down to y=263!
        fill_rect(&mut f, 95, 232, 340, 262, [255, 255, 255]);

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        // Both speaker stroke and Line 1 dialogue stroke must survive!
        assert_eq!(
            px(140, 170),
            0,
            "speaker text on orange banner should be preserved"
        );
        assert_eq!(
            px(180, 246),
            0,
            "Line 1 white dialogue text below tilted banner must not be erased"
        );
    }

    #[test]
    fn preserves_short_dark_text_on_left_of_white_choice_pill() {
        let mut f = Frame::new(1280, 720, vec![0u8; 1280 * 720 * 3]);
        fill_rect(&mut f, 0, 0, 1280, 720, [28, 25, 22]);
        // Bright white rounded-style choice pill (height 44px -> 33px scaled)
        fill_rect(&mut f, 240, 220, 780, 264, [248, 248, 245]);
        // 4 dense dark-brown glyphs ("落ち着け") on the left side of the pill
        for i in 0..4 {
            let gx = 262 + i * 32;
            fill_rect(&mut f, gx, 226, gx + 24, 232, [55, 38, 24]);
            fill_rect(&mut f, gx + 9, 226, gx + 15, 258, [55, 38, 24]);
            fill_rect(&mut f, gx, 252, gx + 24, 258, [55, 38, 24]);
        }

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        for i in 0..4 {
            let gx = 262 + i * 32;
            assert_eq!(
                px(gx + 12, 242),
                0,
                "glyph {i} center stroke on left side of white pill must survive preprocessing"
            );
        }
    }

    #[test]
    fn detects_1080p_white_choice_pill_even_when_left_text_leaves_short_blank_tail() {
        let mut f = Frame::new(1920, 1080, vec![0u8; 1920 * 1080 * 3]);
        fill_rect(&mut f, 0, 0, 1920, 1080, [24, 22, 20]);
        // 460px-wide white choice pill at 1080p with 150px of dark text on the left
        fill_rect(&mut f, 300, 320, 760, 372, [248, 248, 246]);
        for i in 0..4 {
            let gx = 324 + i * 36;
            fill_rect(&mut f, gx, 328, gx + 28, 334, [55, 38, 24]);
            fill_rect(&mut f, gx + 11, 328, gx + 17, 364, [55, 38, 24]);
            fill_rect(&mut f, gx, 358, gx + 28, 364, [55, 38, 24]);
        }

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        // Outer pill border halo must be cleared to white (255), while all 4 glyphs stay black (0)
        assert_eq!(px(300, 320), 255, "pill top-left border halo must be cleared");
        for i in 0..4 {
            let gx = 324 + i * 36;
            assert_eq!(px(gx + 14, 346), 0, "1080p white pill glyph {i} must survive");
        }
    }

    #[test]
    fn detects_dense_blue_on_white_choice_pill_without_filling_white_interiors() {
        // Mirrors P3R highlighted choice pills: dense saturated blue strokes on a bright
        // white pill. Every 2px glyph stroke is followed by only a 2px white gap, so a
        // 3x3 min-filter sees no bright cell anywhere while each grid cell is still 50% white.
        let mut f = Frame::new(480, 120, vec![0u8; 480 * 120 * 3]);
        fill_rect(&mut f, 0, 0, 480, 120, [25, 25, 25]);
        let (x0, x1, y0, y1) = (200usize, 460usize, 30usize, 90usize);
        fill_rect(&mut f, x0, y0, x1, y1, [235, 235, 235]);
        for x in x0..x1 {
            if (x - x0) % 4 < 2 {
                fill_rect(&mut f, x, y0, x + 1, y1, [42, 41, 126]);
            }
        }

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(px(400, 60), 0, "blue stroke inside dense highlighted pill must stay black");
        assert_eq!(
            px(402, 60),
            255,
            "white gap between blue strokes must stay white instead of flooding solid black"
        );
        assert_eq!(
            px(402, y0 + 4),
            255,
            "white gap at highlighted pill top must stay white instead of being framed black"
        );
    }

    #[test]
    fn dense_bright_text_on_dark_panel_is_not_treated_as_a_white_pill() {
        let mut f = Frame::new(480, 120, vec![0u8; 480 * 120 * 3]);
        fill_rect(&mut f, 0, 0, 480, 120, [25, 25, 25]);
        // Dense bright text line on a dark panel: 6px strokes every 16px (~37% bright
        // per grid cell). Per-cell threshold sees a run, but row average is too low to
        // be a white pill background and must not invert bright-on-dark text.
        let (x0, x1, y0, y1) = (96usize, 448usize, 32usize, 88usize);
        for x in x0..x1 {
            if (x - x0) % 16 < 6 {
                fill_rect(&mut f, x, y0, x + 1, y1, [235, 235, 235]);
            }
        }

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(
            px(98, 60),
            0,
            "bright text stroke on dark panel must stay dark foreground"
        );
        assert_eq!(
            px(110, 60),
            255,
            "dark panel background between glyph strokes must stay white background"
        );
    }

    #[test]
    fn rounded_white_pill_corners_do_not_produce_black_bracket_artifacts() {
        let mut f = Frame::new(1920, 1080, vec![0u8; 1920 * 1080 * 3]);
        fill_rect(&mut f, 0, 0, 1920, 1080, [24, 22, 20]);
        // Draw a capsule-shaped white choice pill (x=100..900, y=584..660, radius=38)
        let (x0, x1, y0, y1) = (100i32, 900i32, 584i32, 660i32);
        let r = (y1 - y0) / 2;
        let cy = y0 + r;
        let left_cx = x0 + r;
        let right_cx = x1 - r;
        for y in y0..y1 {
            for x in x0..x1 {
                let inside = if x < left_cx {
                    let dx = x - left_cx;
                    let dy = y - cy;
                    dx * dx + dy * dy <= r * r
                } else if x > right_cx {
                    let dx = x - right_cx;
                    let dy = y - cy;
                    dx * dx + dy * dy <= r * r
                } else {
                    true
                };
                if inside {
                    let idx = (y as usize * 1920 + x as usize) * 3;
                    f.rgb[idx..idx + 3].copy_from_slice(&[250, 250, 248]);
                }
            }
        }
        // Dark glyph strokes inside the pill
        fill_rect(&mut f, 160, 602, 192, 642, [55, 38, 24]);
        fill_rect(&mut f, 210, 602, 242, 642, [55, 38, 24]);

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        // Exterior dark corners of the pill's bounding box must remain white (255), not black brackets!
        assert_eq!(px(106, 588), 255, "top-left rounded corner must not become black bracket");
        assert_eq!(px(106, 656), 255, "bottom-left rounded corner must not become black bracket");
        assert_eq!(px(894, 588), 255, "top-right rounded corner must not become black bracket");
        assert_eq!(px(894, 656), 255, "bottom-right rounded corner must not become black bracket");
        // Interior glyphs must still survive as black (0)
        assert_eq!(px(176, 622), 0, "interior pill glyph 1 must survive");
        assert_eq!(px(226, 622), 0, "interior pill glyph 2 must survive");
    }

    #[test]
    fn dense_white_glyph_gaps_on_dark_background_stay_open() {
        let mut f = Frame::new(200, 120, vec![0u8; 200 * 120 * 3]);
        fill_rect(&mut f, 0, 0, 200, 120, [140, 120, 77]);
        for gx in [80usize, 91, 102] {
            fill_rect(&mut f, gx, 38, gx + 7, 82, [255, 255, 255]);
        }

        let out = preprocess_frame(&f, &[]);
        let px = |x: usize, y: usize| -> u8 {
            let sx = (x as f64 * out.coord_scale) as usize;
            let sy = (y as f64 * out.coord_scale) as usize;
            out.pixels[sy * out.width as usize + sx]
        };
        assert_eq!(px(83, 60), 0, "white glyph stroke must remain foreground");
        assert_eq!(
            px(88, 60),
            255,
            "brown gap between adjacent white strokes must not be misclassified as dark text"
        );
    }

    #[test]
    fn local_median_background_ignores_thin_foreground_strokes() {
        let w = 64usize;
        let h = 64usize;
        let mut src = vec![120u8; w * h];
        for y in 8..56 {
            for x in [20usize, 28, 36] {
                src[y * w + x..y * w + x + 4].fill(255);
            }
        }
        let bg = local_median_background_u8(&src, w, h, 48, 24);
        assert_eq!(bg[32 * w + 25], 120);
    }
}
