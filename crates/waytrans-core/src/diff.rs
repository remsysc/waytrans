use crate::appearance::relative_luminance;
use crate::types::{BackgroundGradient, Frame, Rect, TextBlockStyle};

pub const SIGNATURE_W: u32 = 160;
pub const SIGNATURE_H: u32 = 90;

#[inline]
fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    ((299u32 * r as u32 + 587u32 * g as u32 + 114u32 * b as u32 + 500) / 1000) as u8
}

#[inline]
fn point_in_rects(x: i32, y: i32, rects: &[Rect], pad: i32) -> bool {
    for r in rects {
        if x >= r.left - pad && x < r.right + pad && y >= r.top - pad && y < r.bottom + pad {
            return true;
        }
    }
    false
}

/// Compute a 160x90 grayscale byte thumbnail while masking out active subtitle rects.
pub fn compute_image_signature(frame: &Frame, mask_rects: &[Rect]) -> Vec<u8> {
    let mut out = vec![0u8; (SIGNATURE_W * SIGNATURE_H) as usize];
    if frame.width == 0
        || frame.height == 0
        || frame.rgb.len() < (frame.width * frame.height * 3) as usize
    {
        return out;
    }
    let fw = frame.width as usize;
    let fh = frame.height as usize;

    for sy in 0..SIGNATURE_H {
        let fy = (((sy as f64 + 0.5) * fh as f64) / SIGNATURE_H as f64).floor() as usize;
        let fy = fy.min(fh - 1);
        for sx in 0..SIGNATURE_W {
            let fx = (((sx as f64 + 0.5) * fw as f64) / SIGNATURE_W as f64).floor() as usize;
            let fx = fx.min(fw - 1);
            let val = if point_in_rects(fx as i32, fy as i32, mask_rects, 4) {
                128
            } else {
                let idx = (fy * fw + fx) * 3;
                rgb_to_luma(frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2])
            };
            out[(sy * SIGNATURE_W + sx) as usize] = val;
        }
    }
    out
}

/// Compute a 16x16 grayscale signature of a source bounding box.
pub fn region_patch_signature(frame: &Frame, rect: Rect) -> Option<Vec<u8>> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let x1 = rect.left.clamp(0, frame.width as i32 - 1);
    let y1 = rect.top.clamp(0, frame.height as i32 - 1);
    let x2 = rect.right.clamp(x1 + 1, frame.width as i32);
    let y2 = rect.bottom.clamp(y1 + 1, frame.height as i32);

    let cw = (x2 - x1) as f64;
    let ch = (y2 - y1) as f64;
    let fw = frame.width as usize;
    let mut out = vec![0u8; 16 * 16];

    for sy in 0..16 {
        let fy = (y1 as f64 + ((sy as f64 + 0.5) * ch / 16.0)).floor() as usize;
        let fy = fy.min(frame.height as usize - 1);
        for sx in 0..16 {
            let fx = (x1 as f64 + ((sx as f64 + 0.5) * cw / 16.0)).floor() as usize;
            let fx = fx.min(fw - 1);
            let idx = (fy * fw + fx) * 3;
            out[sy * 16 + sx] = rgb_to_luma(frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]);
        }
    }
    Some(out)
}

/// Compute a 48x24 signature of the border ring around `rect`, masking interior & active pills.
pub fn border_ring_signature(
    frame: &Frame,
    rect: Rect,
    pad: i32,
    mask_rects: &[Rect],
) -> Option<Vec<u8>> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let x1 = (rect.left - pad).max(0);
    let y1 = (rect.top - pad).max(0);
    let x2 = (rect.right + pad).min(frame.width as i32);
    let y2 = (rect.bottom + pad).min(frame.height as i32);
    if x2 <= x1 || y2 <= y1 {
        return None;
    }

    let cw = (x2 - x1) as f64;
    let ch = (y2 - y1) as f64;
    let fw = frame.width as usize;
    let mut out = vec![0u8; 48 * 24];

    for sy in 0..24 {
        let fy = (y1 as f64 + ((sy as f64 + 0.5) * ch / 24.0)).floor() as i32;
        let fy_clamped = fy.clamp(0, frame.height as i32 - 1) as usize;
        for sx in 0..48 {
            let fx = (x1 as f64 + ((sx as f64 + 0.5) * cw / 48.0)).floor() as i32;
            let fx_clamped = fx.clamp(0, frame.width as i32 - 1) as usize;
            let inside_src =
                fx >= rect.left && fx < rect.right && fy >= rect.top && fy < rect.bottom;
            let inside_mask = point_in_rects(fx, fy, mask_rects, 4);
            let val = if inside_src || inside_mask {
                128
            } else {
                let idx = (fy_clamped * fw + fx_clamped) * 3;
                rgb_to_luma(frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2])
            };
            out[sy * 48 + sx] = val;
        }
    }
    Some(out)
}

/// Return true if pixels outside masked areas changed meaningfully.
pub fn has_significant_change(
    prev: &[u8],
    curr: &[u8],
    threshold: u32,
    cell_delta: u8,
    min_changed_cells: usize,
) -> bool {
    if prev.len() != curr.len() {
        return true;
    }
    let mut diff_sum: u32 = 0;
    let mut changed_cells: usize = 0;
    for (&a, &b) in prev.iter().zip(curr.iter()) {
        let d = a.abs_diff(b);
        diff_sum += d as u32;
        if d > cell_delta {
            changed_cells += 1;
            if changed_cells >= min_changed_cells {
                return true;
            }
        }
    }
    diff_sum > threshold
}

fn median_rgb(mut samples: Vec<[u8; 3]>) -> Option<[u8; 3]> {
    if samples.is_empty() {
        return None;
    }
    let mut rs: Vec<u8> = samples.iter().map(|c| c[0]).collect();
    let mut gs: Vec<u8> = samples.iter().map(|c| c[1]).collect();
    let mut bs: Vec<u8> = samples.iter().map(|c| c[2]).collect();
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    let mid = rs.len() / 2;
    samples.clear();
    Some([rs[mid], gs[mid], bs[mid]])
}

fn rgb_to_luma_i32(rgb: [u8; 3]) -> i32 {
    rgb_to_luma(rgb[0], rgb[1], rgb[2]) as i32
}

fn rgb_chebyshev(a: [u8; 3], b: [u8; 3]) -> i32 {
    (a[0] as i32 - b[0] as i32)
        .abs()
        .max((a[1] as i32 - b[1] as i32).abs())
        .max((a[2] as i32 - b[2] as i32).abs())
}

fn rgb_euclid_sq(a: [u8; 3], b: [u8; 3]) -> i32 {
    let dr = a[0] as i32 - b[0] as i32;
    let dg = a[1] as i32 - b[1] as i32;
    let db = a[2] as i32 - b[2] as i32;
    dr * dr + dg * dg + db * db
}

fn rgb_median(samples: &[[u8; 3]]) -> Option<[u8; 3]> {
    median_rgb(samples.to_vec())
}

struct GridSample {
    rgb: [u8; 3],
    x: i32,
    y: i32,
}

fn sample_outer_ring_rgba(frame: &Frame, rect: Rect, pad: i32) -> Option<[u8; 4]> {
    let fw = frame.width as usize;
    let fh = frame.height as usize;
    let x0 = (rect.left - pad).clamp(0, fw as i32 - 1) as usize;
    let y0 = (rect.top - pad).clamp(0, fh as i32 - 1) as usize;
    let x1 = (rect.right + pad).clamp(0, fw as i32 - 1) as usize;
    let y1 = (rect.bottom + pad).clamp(0, fh as i32 - 1) as usize;

    let mut samples: Vec<[u8; 3]> = Vec::with_capacity(96);
    let step_x = ((x1.saturating_sub(x0)) / 20).max(1);
    for x in (x0..=x1).step_by(step_x) {
        for &y in &[y0, y1] {
            let idx = (y * fw + x) * 3;
            samples.push([frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]]);
        }
    }
    let step_y = ((y1.saturating_sub(y0)) / 10).max(1);
    for y in (y0..=y1).step_by(step_y) {
        for &x in &[x0, x1] {
            let idx = (y * fw + x) * 3;
            samples.push([frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]]);
        }
    }
    rgb_median(&samples).map(|c| [c[0], c[1], c[2], 255])
}

pub fn sample_text_block_style(frame: &Frame, rect: Rect) -> Option<TextBlockStyle> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let fw = frame.width as i32;
    let fh = frame.height as i32;
    if frame.rgb.len() < (frame.width as usize) * (frame.height as usize) * 3 {
        return None;
    }
    let left = rect.left.clamp(0, fw);
    let top = rect.top.clamp(0, fh);
    let right = rect.right.clamp(0, fw);
    let bottom = rect.bottom.clamp(0, fh);
    if right <= left || bottom <= top {
        return None;
    }
    let rect = Rect {
        left,
        top,
        right,
        bottom,
    };
    let cw = right - left;
    let ch = bottom - top;
    let cols = (cw as usize).clamp(1, 48);
    let rows = (ch as usize).clamp(1, 24);
    let fw_usize = frame.width as usize;
    let sample_at = |x: i32, y: i32| -> [u8; 3] {
        let idx = ((y as usize) * fw_usize + x as usize) * 3;
        [frame.rgb[idx], frame.rgb[idx + 1], frame.rgb[idx + 2]]
    };

    let mut samples: Vec<GridSample> = Vec::with_capacity(cols * rows);
    for sy in 0..rows {
        let y = (top as f64 + ((sy as f64 + 0.5) * ch as f64) / rows as f64).floor() as i32;
        let y = y.clamp(top, bottom - 1);
        for sx in 0..cols {
            let x = (left as f64 + ((sx as f64 + 0.5) * cw as f64) / cols as f64).floor() as i32;
            let x = x.clamp(left, right - 1);
            samples.push(GridSample {
                rgb: sample_at(x, y),
                x,
                y,
            });
        }
    }
    if samples.is_empty() {
        return None;
    }

    let mut histogram = [0u32; 4096];
    let mut sample_bins: Vec<(usize, usize, usize)> = Vec::with_capacity(samples.len());
    for s in &samples {
        let rb = (s.rgb[0] >> 4) as usize;
        let gb = (s.rgb[1] >> 4) as usize;
        let bb = (s.rgb[2] >> 4) as usize;
        histogram[rb * 256 + gb * 16 + bb] += 1;
        sample_bins.push((rb, gb, bb));
    }

    let mut peak = (0usize, 0usize, 0usize);
    let mut best_sum = 0u32;
    for r in 0..16usize {
        for g in 0..16usize {
            for b in 0..16usize {
                let mut sum = 0u32;
                for dr in -1i32..=1 {
                    let rr = r as i32 + dr;
                    if !(0..16).contains(&rr) {
                        continue;
                    }
                    for dg in -1i32..=1 {
                        let gg = g as i32 + dg;
                        if !(0..16).contains(&gg) {
                            continue;
                        }
                        for db in -1i32..=1 {
                            let bb = b as i32 + db;
                            if !(0..16).contains(&bb) {
                                continue;
                            }
                            sum +=
                                histogram[(rr as usize) * 256 + (gg as usize) * 16 + bb as usize];
                        }
                    }
                }
                if sum > best_sum {
                    best_sum = sum;
                    peak = (r, g, b);
                }
            }
        }
    }

    let mut peak_sum = [0u32; 3];
    let mut peak_count = 0u32;
    for (s, &(rb, gb, bb)) in samples.iter().zip(sample_bins.iter()) {
        if (rb as i32 - peak.0 as i32).abs() <= 1
            && (gb as i32 - peak.1 as i32).abs() <= 1
            && (bb as i32 - peak.2 as i32).abs() <= 1
        {
            peak_sum[0] += s.rgb[0] as u32;
            peak_sum[1] += s.rgb[1] as u32;
            peak_sum[2] += s.rgb[2] as u32;
            peak_count += 1;
        }
    }
    let peak_mean = if peak_count > 0 {
        [
            ((peak_sum[0] + peak_count / 2) / peak_count) as u8,
            ((peak_sum[1] + peak_count / 2) / peak_count) as u8,
            ((peak_sum[2] + peak_count / 2) / peak_count) as u8,
        ]
    } else {
        samples[0].rgb
    };

    let bg_inliers: Vec<[u8; 3]> = samples
        .iter()
        .filter(|s| {
            rgb_chebyshev(s.rgb, peak_mean) <= 34 || rgb_euclid_sq(s.rgb, peak_mean) <= 46 * 46
        })
        .map(|s| s.rgb)
        .collect();
    let bg_rgb = rgb_median(&bg_inliers).unwrap_or(peak_mean);

    let non_bg: Vec<[u8; 3]> = samples
        .iter()
        .filter(|s| rgb_chebyshev(s.rgb, bg_rgb) > 32 && rgb_euclid_sq(s.rgb, bg_rgb) >= 42 * 42)
        .map(|s| s.rgb)
        .collect();

    if non_bg.is_empty() {
        let outer = sample_outer_ring_rgba(frame, rect, 5)
            .unwrap_or([bg_rgb[0], bg_rgb[1], bg_rgb[2], 255]);
        return Some(TextBlockStyle {
            bg_rgba: outer,
            bg_gradient: None,
            fg_rgb: None,
            outline_rgba: None,
            surface_rect: None,
            centered_in_surface: false,
            busy_background: false,
        });
    }

    let total_samples = samples.len().max(1) as f32;
    let inlier_ratio = bg_inliers.len() as f32 / total_samples;
    let busy_background = inlier_ratio < 0.34;

    let bg_gradient = if busy_background {
        None
    } else {
        let mid_x = left + cw / 2;
        let mid_y = top + ch / 2;
        let mut quadrants: [Vec<[u8; 3]>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for s in &samples {
            if rgb_euclid_sq(s.rgb, bg_rgb) <= 52 * 52 {
                let idx = match (s.x < mid_x, s.y < mid_y) {
                    (true, true) => 0,
                    (false, true) => 1,
                    (true, false) => 2,
                    (false, false) => 3,
                };
                quadrants[idx].push(s.rgb);
            }
        }
        let corner = |group: &Vec<[u8; 3]>| -> [u8; 3] {
            if group.len() >= 4 {
                rgb_median(group).unwrap_or(bg_rgb)
            } else {
                bg_rgb
            }
        };
        let top_left = corner(&quadrants[0]);
        let top_right = corner(&quadrants[1]);
        let bottom_left = corner(&quadrants[2]);
        let bottom_right = corner(&quadrants[3]);
        let corners = [top_left, top_right, bottom_left, bottom_right];
        let mut max_luma = f32::NEG_INFINITY;
        let mut min_luma = f32::INFINITY;
        for &c in &corners {
            let l = relative_luminance(c);
            max_luma = max_luma.max(l);
            min_luma = min_luma.min(l);
        }
        let max_luma_span = max_luma - min_luma;
        let mut max_channel_delta = 0i32;
        for ch in 0..3 {
            let hi = corners.iter().map(|c| c[ch] as i32).max().unwrap_or(0);
            let lo = corners.iter().map(|c| c[ch] as i32).min().unwrap_or(0);
            max_channel_delta = max_channel_delta.max(hi - lo);
        }
        if max_luma_span > 0.16 || max_channel_delta > 60 || max_channel_delta <= 6 {
            None
        } else {
            Some(BackgroundGradient {
                top_left,
                top_right,
                bottom_left,
                bottom_right,
            })
        }
    };

    let bg_luma = rgb_to_luma_i32(bg_rgb);
    let mut lighter: Vec<[u8; 3]> = Vec::new();
    let mut darker: Vec<[u8; 3]> = Vec::new();
    for &px in &non_bg {
        let luma = rgb_to_luma_i32(px);
        let max_ch = px[0].max(px[1]).max(px[2]);
        if luma > bg_luma + 26 || (max_ch >= 180 && luma >= bg_luma - 10) {
            lighter.push(px);
        } else if luma < bg_luma - 26 {
            darker.push(px);
        }
    }

    let non_bg_len = non_bg.len().max(1);
    let mut fg_rgb: Option<[u8; 3]> = None;
    let mut outline_rgba: Option<[u8; 4]> = None;
    if lighter.len() >= 6
        && lighter.len() * 100 / non_bg_len >= 8
        && darker.len() >= 8
        && darker.len() * 100 / non_bg_len >= 15
    {
        let mut light_max: Vec<u8> = lighter.iter().map(|c| c[0].max(c[1]).max(c[2])).collect();
        light_max.sort_unstable();
        let light_bright = light_max[(light_max.len() * 3 / 4).min(light_max.len() - 1)] >= 190;
        let mut dark_luma: Vec<i32> = darker.iter().map(|&c| rgb_to_luma_i32(c)).collect();
        dark_luma.sort_unstable();
        let dark_dark = dark_luma[dark_luma.len() / 4] <= 105;
        if light_bright && dark_dark {
            let mut sorted_light = lighter.clone();
            sorted_light.sort_by(|a, b| rgb_euclid_sq(*b, bg_rgb).cmp(&rgb_euclid_sq(*a, bg_rgb)));
            let take_light = ((lighter.len() as f64 * 0.4).ceil() as usize)
                .max(3)
                .min(lighter.len());
            fg_rgb = rgb_median(&sorted_light[..take_light]);
            let mut sorted_dark = darker.clone();
            sorted_dark.sort_by_key(|&c| rgb_to_luma_i32(c));
            let take_dark = ((darker.len() + 1) / 2).max(1).min(darker.len());
            if let Some(out) = rgb_median(&sorted_dark[..take_dark]) {
                outline_rgba = Some([out[0], out[1], out[2], 215]);
            }
        }
    }

    if fg_rgb.is_none() {
        let group_score = |group: &[[u8; 3]]| -> f64 {
            if group.is_empty() {
                return -1.0;
            }
            let mean = group
                .iter()
                .map(|&c| (rgb_euclid_sq(c, bg_rgb) as f64).sqrt())
                .sum::<f64>()
                / group.len() as f64;
            group.len() as f64 * mean
        };
        let mut chosen: Vec<[u8; 3]> = if !lighter.is_empty()
            && (darker.is_empty() || group_score(&lighter) >= group_score(&darker))
        {
            lighter.clone()
        } else if !darker.is_empty() {
            darker.clone()
        } else {
            non_bg.clone()
        };
        chosen.sort_by(|a, b| rgb_euclid_sq(*b, bg_rgb).cmp(&rgb_euclid_sq(*a, bg_rgb)));
        let take = ((chosen.len() as f64 * 0.45).ceil() as usize)
            .max(3)
            .min(chosen.len());
        fg_rgb = rgb_median(&chosen[..take]);
        outline_rgba = None;
    }

    let mut surface_rect = None;
    let mut centered_in_surface = false;
    if !busy_background {
        let initial = bg_rgb;
        let probe_samples = |running: &mut [i32; 3], points: &[(i32, i32)]| -> usize {
            let mut matching = Vec::new();
            for &(x, y) in points {
                if x < 0 || x >= fw || y < 0 || y >= fh {
                    continue;
                }
                let color = sample_at(x, y);
                let current = [running[0] as u8, running[1] as u8, running[2] as u8];
                if rgb_euclid_sq(color, current) <= 38 * 38
                    && rgb_euclid_sq(color, initial) <= 64 * 64
                {
                    matching.push(color);
                }
            }
            let matched = matching.len();
            if let Some(median) = rgb_median(&matching) {
                for channel in 0..3 {
                    running[channel] = (running[channel] * 3 + median[channel] as i32) / 4;
                }
            }
            matched
        };
        let w = rect.width();
        let h = rect.height();
        let x0 = (left + w / 16).clamp(0, fw - 1);
        let x1 = (right - w / 16).clamp(0, fw - 1);
        let xs: Vec<i32> = (0..17).map(|i| x0 + (x1 - x0) * i / 16).collect();
        let cy = (top + bottom) / 2;
        let mut probed_top = cy;
        let mut running_up = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut misses_up = 0usize;
        let mut offset = 2;
        while offset <= h / 2 + 80 {
            let y = cy - offset;
            if y < 0 {
                break;
            }
            let points: Vec<(i32, i32)> = xs.iter().map(|&x| (x, y)).collect();
            let req = if y < top { 4 } else { 2 };
            if probe_samples(&mut running_up, &points) >= req {
                probed_top = y;
                misses_up = 0;
            } else {
                misses_up += 1;
                if y < top || misses_up >= 3 {
                    break;
                }
            }
            offset += 2;
        }
        let mut probed_bottom = cy + 1;
        let mut running_down = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut misses_down = 0usize;
        let mut offset = 2;
        while offset <= h / 2 + 80 {
            let y = cy + offset - 1;
            if y >= fh {
                break;
            }
            let points: Vec<(i32, i32)> = xs.iter().map(|&x| (x, y)).collect();
            let req = if y >= bottom { 4 } else { 2 };
            if probe_samples(&mut running_down, &points) >= req {
                probed_bottom = y + 1;
                misses_down = 0;
            } else {
                misses_down += 1;
                if y >= bottom || misses_down >= 3 {
                    break;
                }
            }
            offset += 2;
        }

        let ph = probed_bottom - probed_top;
        let y0 = (probed_top + ph / 6).clamp(0, fh - 1);
        let y1 = (probed_bottom - ph / 6).clamp(0, fh - 1);
        let ys: Vec<i32> = (0..5).map(|i| y0 + (y1 - y0) * i / 4).collect();
        let mut probed_left = left;
        let mut running_left = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut offset = 2;
        while offset <= 640 {
            let x = left - offset;
            if x < 0 {
                break;
            }
            let points: Vec<(i32, i32)> = ys.iter().map(|&y| (x, y)).collect();
            if probe_samples(&mut running_left, &points) >= 2 {
                probed_left = x;
                offset += 2;
            } else {
                break;
            }
        }
        let mut probed_right = right;
        let mut running_right = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut offset = 2;
        while offset <= 640 {
            let x = right + offset - 1;
            if x >= fw {
                break;
            }
            let points: Vec<(i32, i32)> = ys.iter().map(|&y| (x, y)).collect();
            if probe_samples(&mut running_right, &points) >= 2 {
                probed_right = x + 1;
                offset += 2;
            } else {
                break;
            }
        }

        let surf = Rect {
            left: probed_left,
            top: probed_top,
            right: probed_right,
            bottom: probed_bottom,
        };
        if probed_top <= rect.top + 4
            && probed_bottom >= rect.bottom - (rect.height() / 3).max(16)
            && probed_left <= rect.left + 4
            && probed_right >= rect.right - 4
            && surf.width() >= (rect.width() * 3) / 4
            && surf.height() >= (rect.height() / 2).max(16)
        {
            centered_in_surface = surf.left > 8
                && surf.right < fw - 8
                && surf.height() <= (rect.height() as f32 * 2.4) as i32
                && surf.width() >= rect.width() + 72
                && rect.left - surf.left >= 32
                && surf.right - rect.right >= 32
                && ((rect.left + rect.right) - (surf.left + surf.right)).abs()
                    <= (surf.width() as f32 * 0.24) as i32;
            surface_rect = Some(surf);
        }
    }

    Some(TextBlockStyle {
        bg_rgba: [bg_rgb[0], bg_rgb[1], bg_rgb[2], 255],
        bg_gradient,
        fg_rgb,
        outline_rgba,
        surface_rect,
        centered_in_surface,
        busy_background,
    })
}

pub fn sample_local_background_gradient(frame: &Frame, rect: Rect) -> Option<BackgroundGradient> {
    sample_text_block_style(frame, rect).and_then(|s| s.bg_gradient)
}

pub fn underlay_signature(frame: &Frame, rect: Rect) -> Option<Vec<u8>> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let fw = frame.width as i32;
    let fh = frame.height as i32;
    if frame.rgb.len() < (frame.width * frame.height * 3) as usize {
        return None;
    }
    let left = rect.left.max(0);
    let top = rect.top.max(0);
    let right = rect.right.min(fw);
    let bottom = rect.bottom.min(fh);
    if right <= left || bottom <= top {
        return None;
    }
    const COLS: usize = 48;
    const ROWS: usize = 16;
    let cw = (right - left) as f64;
    let ch = (bottom - top) as f64;
    let mut out = vec![0u8; COLS * ROWS * 6];
    for sy in 0..ROWS {
        let cy = top + (((sy as f64 + 0.5) * ch) / ROWS as f64).floor() as i32;
        for sx in 0..COLS {
            let cx = left + (((sx as f64 + 0.5) * cw) / COLS as f64).floor() as i32;
            let mut lo = [255u8; 3];
            let mut hi = [0u8; 3];
            for dy in -1..=1 {
                let y = (cy + dy).clamp(top, bottom - 1);
                for dx in -1..=1 {
                    let x = (cx + dx).clamp(left, right - 1);
                    let idx = ((y as usize) * frame.width as usize + x as usize) * 3;
                    if idx + 2 < frame.rgb.len() {
                        let r = frame.rgb[idx];
                        let g = frame.rgb[idx + 1];
                        let b = frame.rgb[idx + 2];
                        lo[0] = lo[0].min(r);
                        lo[1] = lo[1].min(g);
                        lo[2] = lo[2].min(b);
                        hi[0] = hi[0].max(r);
                        hi[1] = hi[1].max(g);
                        hi[2] = hi[2].max(b);
                    }
                }
            }
            let out_idx = (sy * COLS + sx) * 6;
            out[out_idx..out_idx + 3].copy_from_slice(&lo);
            out[out_idx + 3..out_idx + 6].copy_from_slice(&hi);
        }
    }
    Some(out)
}

pub fn underlay_signature_changed(prev: &[u8], curr: &[u8]) -> bool {
    if prev.len() != curr.len() || prev.len() % 6 != 0 {
        return true;
    }
    let mut strong = 0usize;
    for (a, b) in prev.chunks_exact(6).zip(curr.chunks_exact(6)) {
        let d = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0);
        if d >= 3 {
            strong += 1;
            if strong >= 4 {
                return true;
            }
        }
    }
    false
}

pub fn sample_local_background_rgba(frame: &Frame, rect: Rect) -> Option<[u8; 4]> {
    sample_text_block_style(frame, rect).map(|s| s.bg_rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_small_localized_change_and_ignores_masked_area() {
        let mut base = Frame::new(1920, 1080, vec![30u8; 1920 * 1080 * 3]);
        let mut changed = base.clone();
        for y in 900..930 {
            for x in 800..940 {
                let idx = (y * 1920 + x) * 3;
                changed.rgb[idx] = 135;
                changed.rgb[idx + 1] = 135;
                changed.rgb[idx + 2] = 135;
            }
        }
        let s1 = compute_image_signature(&base, &[]);
        let s2 = compute_image_signature(&changed, &[]);
        assert!(has_significant_change(&s1, &s2, 450, 12, 8));

        // Mask out the changed rectangle
        let mask = vec![Rect::from_xywh(800, 900, 140, 30)];
        let m1 = compute_image_signature(&base, &mask);
        let m2 = compute_image_signature(&changed, &mask);
        assert!(!has_significant_change(&m1, &m2, 450, 12, 8));
        base.rgb[0] = 30;
    }

    #[test]
    fn underlay_signature_detects_small_multi_cell_rgb_deltas_and_ignores_two_level_noise() {
        let rect = Rect::from_xywh(10, 10, 80, 40);
        let mut base_rgb = vec![0u8; 100 * 60 * 3];
        for px in base_rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[100, 100, 100]);
        }
        let base = Frame::new(100, 60, base_rgb);
        let mut changed_rgb = base.rgb.clone();
        for y in 20..40 {
            for x in 20..60 {
                let idx = (y * 100 + x) * 3;
                changed_rgb[idx] = 104;
                changed_rgb[idx + 1] = 104;
                changed_rgb[idx + 2] = 104;
            }
        }
        let changed = Frame::new(100, 60, changed_rgb);
        let prev = underlay_signature(&base, rect).unwrap();
        let curr = underlay_signature(&changed, rect).unwrap();
        assert!(underlay_signature_changed(&prev, &curr));

        let mut noise_rgb = base.rgb.clone();
        for y in 20..40 {
            for x in 20..60 {
                let idx = (y * 100 + x) * 3;
                noise_rgb[idx] = 102;
                noise_rgb[idx + 1] = 102;
                noise_rgb[idx + 2] = 102;
            }
        }
        let noise = Frame::new(100, 60, noise_rgb);
        let noisy = underlay_signature(&noise, rect).unwrap();
        assert!(!underlay_signature_changed(&prev, &noisy));

        let mut light_bg_rgb = vec![0u8; 100 * 60 * 3];
        for px in light_bg_rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[240, 235, 220]);
        }
        let light_base = Frame::new(100, 60, light_bg_rgb.clone());
        let mut dark_stroke_rgb = light_bg_rgb;
        for y in (18..42).step_by(4) {
            for x in 20..70 {
                let idx = (y * 100 + x) * 3;
                dark_stroke_rgb[idx] = 234;
                dark_stroke_rgb[idx + 1] = 229;
                dark_stroke_rgb[idx + 2] = 214;
            }
        }
        let dark_stroke = Frame::new(100, 60, dark_stroke_rgb);
        let prev_light = underlay_signature(&light_base, rect).unwrap();
        let curr_light = underlay_signature(&dark_stroke, rect).unwrap();
        assert!(underlay_signature_changed(&prev_light, &curr_light));
    }

    #[test]
    fn samples_local_background_color_around_rect() {
        let mut rgb = vec![0u8; 100 * 80 * 3];
        for px in rgb.chunks_exact_mut(3) {
            px[0] = 240;
            px[1] = 235;
            px[2] = 220;
        }
        // Simulate text + 2px dark drop-shadow halo immediately outside rect
        for y in 23..47 {
            for x in 18..72 {
                let idx = (y * 100 + x) * 3;
                rgb[idx] = 10;
                rgb[idx + 1] = 10;
                rgb[idx + 2] = 10;
            }
        }
        let frame = Frame::new(100, 80, rgb);
        let sampled = sample_local_background_rgba(&frame, Rect::from_xywh(20, 25, 50, 20));
        assert_eq!(sampled, Some([240, 235, 220, 255]));
    }

    #[test]
    fn surface_probe_stops_at_pill_edge_and_rejects_full_screen_centering() {
        let mut rgb = vec![30u8; 200 * 100 * 3];
        for y in 30..65 {
            for x in 30..170 {
                let i = (y * 200 + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[238, 238, 238]);
            }
        }
        for y in 42..53 {
            for x in 68..82 {
                let i = (y * 200 + x) * 3;
                rgb[i..i + 3].copy_from_slice(&[35, 35, 35]);
            }
        }
        let pill_frame = Frame::new(200, 100, rgb);
        let style = sample_text_block_style(&pill_frame, Rect::from_xywh(60, 38, 80, 22))
            .expect("pill style");
        assert!(style.surface_rect.expect("pill bounds").bottom <= 67);

        let full_frame = Frame::new(200, 100, vec![35u8; 200 * 100 * 3]);
        let full = sample_text_block_style(&full_frame, Rect::from_xywh(60, 38, 80, 22))
            .expect("full screen style");
        if let Some(surf) = full.surface_rect {
            assert_eq!(surf.left, 0);
            assert!(!full.centered_in_surface);
        }
    }
}
