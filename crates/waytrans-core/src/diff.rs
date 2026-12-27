use crate::appearance::relative_luminance;
use crate::types::{BackgroundGradient, BackgroundPatch, Frame, Rect, TextBlockStyle};

pub const SIGNATURE_W: u32 = 160;
pub const SIGNATURE_H: u32 = 90;

#[inline]
fn find_histogram_peak_8x8x8(hist: &[u32; 512]) -> (usize, usize, usize) {
    let mut tmp1 = [0u32; 512];
    for r in 0..8 {
        for g in 0..8 {
            for b in 0..8 {
                let mut s = hist[r * 64 + g * 8 + b];
                if r > 0 {
                    s += hist[(r - 1) * 64 + g * 8 + b];
                }
                if r + 1 < 8 {
                    s += hist[(r + 1) * 64 + g * 8 + b];
                }
                tmp1[r * 64 + g * 8 + b] = s;
            }
        }
    }
    let mut tmp2 = [0u32; 512];
    for r in 0..8 {
        for g in 0..8 {
            for b in 0..8 {
                let mut s = tmp1[r * 64 + g * 8 + b];
                if g > 0 {
                    s += tmp1[r * 64 + (g - 1) * 8 + b];
                }
                if g + 1 < 8 {
                    s += tmp1[r * 64 + (g + 1) * 8 + b];
                }
                tmp2[r * 64 + g * 8 + b] = s;
            }
        }
    }
    let mut best = (0usize, 0usize, 0usize);
    let mut best_score = 0u32;
    for r in 0..8 {
        for g in 0..8 {
            for b in 0..8 {
                let mut s = tmp2[r * 64 + g * 8 + b];
                if b > 0 {
                    s += tmp2[r * 64 + g * 8 + (b - 1)];
                }
                if b + 1 < 8 {
                    s += tmp2[r * 64 + g * 8 + (b + 1)];
                }
                if s > best_score {
                    best_score = s;
                    best = (r, g, b);
                }
            }
        }
    }
    best
}

pub fn sample_background_patch(frame: &Frame, rect: Rect) -> Option<BackgroundPatch> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let fw = frame.width as usize;
    let fh = frame.height as usize;
    if frame.rgb.len() < fw.checked_mul(fh)?.checked_mul(3)? {
        return None;
    }
    let (x0, y0, x1, y1) = (
        (rect.left as i64).max(0).min(fw as i64) as usize,
        (rect.top as i64).max(0).min(fh as i64) as usize,
        (rect.right as i64).max(0).min(fw as i64) as usize,
        (rect.bottom as i64).max(0).min(fh as i64) as usize,
    );
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let core_h = (y1 - y0).max(1);
    let sweep_left_pad = ((core_h as f32 * 0.75).round() as usize).clamp(16, 48);
    let marker_left_pad = ((core_h as f32 * 1.9).round() as usize).clamp(44, 112);
    let sweep_right_pad = ((core_h as f32 * 1.45).round() as usize).clamp(20, 96);
    let (wx0, wy0, wx1, wy1) = (
        x0.saturating_sub(marker_left_pad + 8),
        y0.saturating_sub(10),
        (x1 + sweep_right_pad + 8).min(fw),
        (y1 + 10).min(fh),
    );
    let (cw, ch) = (wx1 - wx0, wy1 - wy0);
    let (cx0, cy0, cx1, cy1) = (x0 - wx0, y0 - wy0, x1 - wx0, y1 - wy0);
    let mut crop = Vec::with_capacity(cw * ch);
    for y in wy0..wy1 {
        for x in wx0..wx1 {
            let i = (y * fw + x) * 3;
            crop.push([frame.rgb[i], frame.rgb[i + 1], frame.rgb[i + 2]]);
        }
    }
    let mut hist = [0u32; 512];
    for y in (cy0..cy1).step_by(2) {
        for x in (cx0..cx1).step_by(2) {
            let p = crop[y * cw + x];
            hist[(p[0] as usize >> 5) * 64 + (p[1] as usize >> 5) * 8 + (p[2] as usize >> 5)] += 1;
        }
    }
    let (pr, pg, pb) = find_histogram_peak_8x8x8(&hist);
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    for y in (cy0..cy1).step_by(2) {
        for x in (cx0..cx1).step_by(2) {
            let p = crop[y * cw + x];
            let (r, g, b) = (p[0] as usize >> 5, p[1] as usize >> 5, p[2] as usize >> 5);
            if r.abs_diff(pr) <= 1 && g.abs_diff(pg) <= 1 && b.abs_diff(pb) <= 1 {
                rs.push(p[0]);
                gs.push(p[1]);
                bs.push(p[2]);
            }
        }
    }
    let median = |v: &mut Vec<u8>| -> u8 {
        let m = v.len() / 2;
        v.select_nth_unstable(m);
        v[m]
    };
    let peak_rgb = if rs.is_empty() {
        [
            (pr * 32 + 16) as u8,
            (pg * 32 + 16) as u8,
            (pb * 32 + 16) as u8,
        ]
    } else {
        [median(&mut rs), median(&mut gs), median(&mut bs)]
    };
    let core_area = (cx1 - cx0) * (cy1 - cy0);
    let surface_count = crop
        .iter()
        .enumerate()
        .filter(|(i, p)| {
            let x = i % cw;
            let y = i / cw;
            x >= cx0 && x < cx1 && y >= cy0 && y < cy1 && rgb_euclid_sq(**p, peak_rgb) <= 68 * 68
        })
        .count();
    let coherent = surface_count as f32 / core_area.max(1) as f32 >= 0.42;
    let mut xs: Vec<usize> = (0..cw).step_by(8).collect();
    if xs.last().copied() != Some(cw - 1) {
        xs.push(cw - 1);
    }
    let mut ys: Vec<usize> = (0..ch).step_by(8).collect();
    if ys.last().copied() != Some(ch - 1) {
        ys.push(ch - 1);
    }
    let mut grid = vec![[0u8; 3]; xs.len() * ys.len()];
    for (gy, &cy) in ys.iter().enumerate() {
        for (gx, &cx) in xs.iter().enumerate() {
            let (sample_y0, sample_y1) = if coherent {
                (cy.saturating_sub(20).max(cy0), (cy + 20).min(cy1 - 1))
            } else {
                (cy.saturating_sub(20), (cy + 20).min(ch - 1))
            };
            let (sample_y0, sample_y1) = if sample_y0 <= sample_y1 {
                (sample_y0, sample_y1)
            } else {
                (cy0, cy1 - 1)
            };
            let (sample_x0, sample_x1) = if coherent {
                let sx0 = cx.saturating_sub(20).max(cx0);
                let sx1 = (cx + 20).min(cx1 - 1);
                if sx0 <= sx1 {
                    (sx0, sx1)
                } else if cx < cx0 {
                    (cx0, (cx0 + 120).min(cx1 - 1))
                } else {
                    (cx1.saturating_sub(120).max(cx0), cx1 - 1)
                }
            } else {
                (cx.saturating_sub(20), (cx + 20).min(cw - 1))
            };
            let mut all_r = Vec::new();
            let mut all_g = Vec::new();
            let mut all_b = Vec::new();
            let mut surf_r = Vec::new();
            let mut surf_g = Vec::new();
            let mut surf_b = Vec::new();
            for sy in (sample_y0..=sample_y1).step_by(3) {
                for sx in (sample_x0..=sample_x1).step_by(3) {
                    let p = crop[sy * cw + sx];
                    all_r.push(p[0]);
                    all_g.push(p[1]);
                    all_b.push(p[2]);
                    if rgb_euclid_sq(p, peak_rgb) <= 68 * 68 {
                        surf_r.push(p[0]);
                        surf_g.push(p[1]);
                        surf_b.push(p[2]);
                    }
                }
            }
            let value =
                if coherent && surf_r.len() * 100 >= all_r.len().max(1) * 45 && surf_r.len() >= 6 {
                    [
                        median(&mut surf_r),
                        median(&mut surf_g),
                        median(&mut surf_b),
                    ]
                } else {
                    [median(&mut all_r), median(&mut all_g), median(&mut all_b)]
                };
            grid[gy * xs.len() + gx] = value;
        }
    }
    let mut bg_est = vec![[0u8; 3]; cw * ch];
    let mut bg_min_dist2 = vec![0i32; cw * ch];
    for y in 0..ch {
        let yi = ys.partition_point(|&v| v < y);
        let y0i = yi.saturating_sub(1);
        let y1i = yi.min(ys.len() - 1);
        let ty = if y0i == y1i {
            0.0
        } else {
            (y - ys[y0i]) as f32 / (ys[y1i] - ys[y0i]) as f32
        };
        for x in 0..cw {
            let xi = xs.partition_point(|&v| v < x);
            let x0i = xi.saturating_sub(1);
            let x1i = xi.min(xs.len() - 1);
            let tx = if x0i == x1i {
                0.0
            } else {
                (x - xs[x0i]) as f32 / (xs[x1i] - xs[x0i]) as f32
            };
            let a = grid[y0i * xs.len() + x0i];
            let b = grid[y0i * xs.len() + x1i];
            let c = grid[y1i * xs.len() + x0i];
            let d = grid[y1i * xs.len() + x1i];
            let interp = std::array::from_fn(|ch| {
                ((a[ch] as f32 * (1. - tx) + b[ch] as f32 * tx) * (1. - ty)
                    + (c[ch] as f32 * (1. - tx) + d[ch] as f32 * tx) * ty)
                    .round()
                    .clamp(0., 255.) as u8
            });
            let idx = y * cw + x;
            bg_est[idx] = interp;
            let px = crop[idx];
            bg_min_dist2[idx] = rgb_euclid_sq(px, interp)
                .min(rgb_euclid_sq(px, a))
                .min(rgb_euclid_sq(px, b))
                .min(rgb_euclid_sq(px, c))
                .min(rgb_euclid_sq(px, d));
        }
    }
    fn dilate_box(mask: &[bool], w: usize, h: usize, r: usize) -> Vec<bool> {
        let mut tmp = vec![false; mask.len()];
        let mut out = vec![false; mask.len()];
        let mut prefix = vec![0usize; w.max(h) + 1];
        for y in 0..h {
            prefix[0] = 0;
            for x in 0..w {
                prefix[x + 1] = prefix[x] + mask[y * w + x] as usize;
            }
            for x in 0..w {
                let a = x.saturating_sub(r);
                let b = (x + r + 1).min(w);
                tmp[y * w + x] = prefix[b] > prefix[a];
            }
        }
        for x in 0..w {
            prefix[0] = 0;
            for y in 0..h {
                prefix[y + 1] = prefix[y] + tmp[y * w + x] as usize;
            }
            for y in 0..h {
                let a = y.saturating_sub(r);
                let b = (y + r + 1).min(h);
                out[y * w + x] = prefix[b] > prefix[a];
            }
        }
        out
    }
    let (mut ex0, ey0, mut ex1, ey1) = (
        cx0.saturating_sub(3),
        cy0.saturating_sub(3),
        (cx1 + 3).min(cw),
        (cy1 + 3).min(ch),
    );
    let mut foreign = vec![false; cw * ch];
    let mut ink = vec![false; cw * ch];
    if coherent {
        let non_bg: Vec<bool> = bg_min_dist2.iter().map(|&d2| d2 > 26 * 26).collect();
        let core_w = (cx1 - cx0).max(1);
        let band_h = (cy1 - cy0).max(1);
        let max_gap = ((band_h as f32 * 0.42).round() as usize).clamp(10, 24);
        let left_limit = cx0.saturating_sub(sweep_left_pad);
        let right_limit = (cx1 + sweep_right_pad).min(cw);
        let col_ink_kind = |x: usize| -> i8 {
            let top_border = cy0 >= 3
                && non_bg[(cy0 - 3) * cw + x]
                && non_bg[(cy0 - 2) * cw + x]
                && non_bg[(cy0 - 1) * cw + x]
                && non_bg[cy0 * cw + x];
            let bot_border = cy1 + 3 <= ch
                && non_bg[(cy1 - 1) * cw + x]
                && non_bg[cy1 * cw + x]
                && non_bg[(cy1 + 1) * cw + x]
                && non_bg[(cy1 + 2) * cw + x];
            if top_border || bot_border {
                return -1;
            }
            let mut count = 0usize;
            for y in cy0..cy1 {
                if bg_min_dist2[y * cw + x] > 22 * 22 {
                    count += 1;
                }
            }
            if count * 100 >= band_h * 88 {
                -1
            } else if count >= 2 {
                1
            } else {
                0
            }
        };
        let mut swept_left = cx0;
        let mut gap = 0usize;
        let mut hit_left_border = false;
        for x in (left_limit..cx0).rev() {
            match col_ink_kind(x) {
                -1 => {
                    hit_left_border = true;
                    break;
                }
                1 => {
                    swept_left = x;
                    gap = 0;
                }
                _ => {
                    gap += 1;
                    if gap > max_gap {
                        break;
                    }
                }
            }
        }
        // Probe further left for an isolated narrow VN narration cursor (e.g. `>`, `＞`, `▶`)
        // separated by a space when OCR drops/strips the leading marker.
        if !hit_left_border && swept_left > 0 {
            let marker_left_limit = cx0.saturating_sub(marker_left_pad);
            let marker_max_gap = ((band_h as f32 * 1.15).round() as usize).clamp(24, 64);
            let marker_max_w = ((band_h as f32 * 0.85).round() as usize).clamp(14, 42);
            let mut probe_x = swept_left;
            let mut space_gap = 0usize;
            let mut marker_right: Option<usize> = None;
            while probe_x > marker_left_limit && space_gap <= marker_max_gap {
                probe_x -= 1;
                match col_ink_kind(probe_x) {
                    -1 => break,
                    1 => {
                        marker_right = Some(probe_x);
                        break;
                    }
                    _ => {
                        space_gap += 1;
                    }
                }
            }
            if let Some(m_right) = marker_right {
                let mut m_left = m_right;
                let mut inner_gap = 0usize;
                let mut invalid_marker = false;
                let mut x = m_right;
                while x > marker_left_limit {
                    x -= 1;
                    match col_ink_kind(x) {
                        -1 => {
                            invalid_marker = true;
                            break;
                        }
                        1 => {
                            m_left = x;
                            inner_gap = 0;
                            if m_right - m_left + 1 > marker_max_w {
                                invalid_marker = true;
                                break;
                            }
                        }
                        _ => {
                            inner_gap += 1;
                            if inner_gap > 2 {
                                break;
                            }
                        }
                    }
                }
                let marker_w = m_right - m_left + 1;
                if !invalid_marker && marker_w >= 3 && marker_w <= marker_max_w {
                    let clean_left = (1..=3).all(|d| m_left >= d && col_ink_kind(m_left - d) == 0);
                    if clean_left {
                        swept_left = m_left;
                    }
                }
            }
        }
        let mut swept_right = cx1;
        gap = 0;
        for x in cx1..right_limit {
            match col_ink_kind(x) {
                -1 => break,
                1 => {
                    swept_right = x + 1;
                    gap = 0;
                }
                _ => {
                    gap += 1;
                    if gap > max_gap {
                        break;
                    }
                }
            }
        }
        ex0 = swept_left.saturating_sub(3);
        ex1 = (swept_right + 3).min(cw);

        for y in 0..ch {
            if y < cy0 || y >= cy1 {
                for x in 0..cw {
                    let i = y * cw + x;
                    if rgb_euclid_sq(crop[i], peak_rgb) > 68 * 68 {
                        foreign[i] = true;
                    }
                }
            }
        }
        for y in 0..ch {
            let count = (cx0..cx1).filter(|&x| non_bg[y * cw + x]).count();
            if count * 100 >= core_w * 65 {
                for x in 0..cw {
                    if non_bg[y * cw + x] {
                        foreign[y * cw + x] = true;
                    }
                }
            } else if y >= cy0 {
                break;
            }
        }
        for y in (0..ch).rev() {
            let count = (cx0..cx1).filter(|&x| non_bg[y * cw + x]).count();
            if count * 100 >= core_w * 65 {
                for x in 0..cw {
                    if non_bg[y * cw + x] {
                        foreign[y * cw + x] = true;
                    }
                }
            } else if y < cy1 {
                break;
            }
        }
        for y in 0..ch {
            for x in 0..cw {
                let i = y * cw + x;
                if (x < ex0 || x >= ex1 || y < ey0 || y >= ey1) && non_bg[i] {
                    foreign[i] = true;
                } else if x >= ex0 && x < ex1 && y >= ey0 && y < ey1 {
                    ink[i] = !foreign[i] && bg_min_dist2[i] > 20 * 20;
                }
            }
        }
    } else {
        let mut bright = vec![false; cw * ch];
        for y in ey0..ey1 {
            for x in ex0..ex1 {
                let i = y * cw + x;
                bright[i] = bg_min_dist2[i] > 36 * 36
                    && rgb_to_luma_i32(crop[i]) - rgb_to_luma_i32(bg_est[i]) > 42;
            }
        }
        let near = dilate_box(&bright, cw, ch, 3);
        for y in ey0..ey1 {
            for x in ex0..ex1 {
                let i = y * cw + x;
                let pl = rgb_to_luma_i32(crop[i]);
                let bl = rgb_to_luma_i32(bg_est[i]);
                let strong = bg_min_dist2[i] > 52 * 52
                    || (bg_min_dist2[i] > 32 * 32 && (pl - bl).abs() > 36);
                ink[i] = strong || (near[i] && bg_min_dist2[i] > 18 * 18 && bl - pl > 18);
            }
        }
    }
    let dilated = dilate_box(&ink, cw, ch, 3);
    let ink_dilated: Vec<bool> = dilated
        .iter()
        .zip(&foreign)
        .map(|(&a, &b)| a && !b)
        .collect();
    if !ink_dilated.iter().any(|&v| v) {
        return None;
    }
    let valid: Vec<bool> = ink_dilated
        .iter()
        .zip(&foreign)
        .map(|(&a, &b)| !a && !b)
        .collect();
    let mut recon: Vec<[f32; 3]> = crop.iter().map(|p| p.map(|v| v as f32)).collect();
    let mut hi = vec![[0f32; 3]; cw * ch];
    let mut hw = vec![0f32; cw * ch];
    let mut vi = vec![[0f32; 3]; cw * ch];
    let mut vw = vec![0f32; cw * ch];
    for y in 0..ch {
        let mut x = 0;
        while x < cw {
            if !ink_dilated[y * cw + x] {
                x += 1;
                continue;
            }
            let s = x;
            while x < cw && ink_dilated[y * cw + x] {
                x += 1;
            }
            let e = x;
            let run = e - s;
            let l = s > 0 && valid[y * cw + s - 1];
            let r = e < cw && valid[y * cw + e];
            for k in 0..run {
                let i = y * cw + s + k;
                let (v, wt) = if l && r {
                    let t = (k + 1) as f32 / (run + 1) as f32;
                    (
                        std::array::from_fn(|c| {
                            crop[y * cw + s - 1][c] as f32 * (1. - t)
                                + crop[y * cw + e][c] as f32 * t
                        }),
                        1. / ((k + 1).min(run - k) as f32 + 0.5),
                    )
                } else if l {
                    (
                        crop[y * cw + s - 1].map(|v| v as f32),
                        0.25 / ((k + 1) as f32 + 0.5),
                    )
                } else if r {
                    (
                        crop[y * cw + e].map(|v| v as f32),
                        0.25 / ((run - k) as f32 + 0.5),
                    )
                } else {
                    continue;
                };
                hi[i] = v;
                hw[i] = wt;
            }
        }
    }
    for x in 0..cw {
        let mut y = 0;
        while y < ch {
            if !ink_dilated[y * cw + x] {
                y += 1;
                continue;
            }
            let s = y;
            while y < ch && ink_dilated[y * cw + x] {
                y += 1;
            }
            let e = y;
            let run = e - s;
            let l = s > 0 && valid[(s - 1) * cw + x];
            let r = e < ch && valid[e * cw + x];
            for k in 0..run {
                let i = (s + k) * cw + x;
                let (v, wt) = if l && r {
                    let t = (k + 1) as f32 / (run + 1) as f32;
                    (
                        std::array::from_fn(|c| {
                            crop[(s - 1) * cw + x][c] as f32 * (1. - t)
                                + crop[e * cw + x][c] as f32 * t
                        }),
                        1. / ((k + 1).min(run - k) as f32 + 0.5),
                    )
                } else if l {
                    (
                        crop[(s - 1) * cw + x].map(|v| v as f32),
                        0.25 / ((k + 1) as f32 + 0.5),
                    )
                } else if r {
                    (
                        crop[e * cw + x].map(|v| v as f32),
                        0.25 / ((run - k) as f32 + 0.5),
                    )
                } else {
                    continue;
                };
                vi[i] = v;
                vw[i] = wt;
            }
        }
    }
    for i in 0..cw * ch {
        if ink_dilated[i] {
            let tw = hw[i] + vw[i];
            recon[i] = if tw > 0. {
                std::array::from_fn(|c| (hi[i][c] * hw[i] + vi[i][c] * vw[i]) / tw)
            } else {
                bg_est[i].map(|v| v as f32)
            };
        }
    }
    let mut coords = Vec::new();
    for y in 0..ch {
        for x in 0..cw {
            if ink_dilated[y * cw + x] {
                coords.push((x, y));
            }
        }
    }
    let relax_iters = if coherent { 4 } else { 8 };
    for _ in 0..relax_iters {
        for &(x, y) in &coords {
            let i = y * cw + x;
            let mut sum = [0f32; 3];
            let mut n = 0f32;
            for ni in [
                if x > 0 { Some(i - 1) } else { None },
                if x + 1 < cw { Some(i + 1) } else { None },
                if y > 0 { Some(i - cw) } else { None },
                if y + 1 < ch { Some(i + cw) } else { None },
            ]
            .into_iter()
            .flatten()
            {
                if !foreign[ni] {
                    for c in 0..3 {
                        sum[c] += recon[ni][c];
                    }
                    n += 1.;
                }
            }
            if n > 0. {
                recon[i] = sum.map(|v| v / n);
            }
        }
    }
    let ext0 = dilate_box(&ink_dilated, cw, ch, 2);
    let alpha: Vec<bool> = ext0.iter().zip(&foreign).map(|(&a, &b)| a && !b).collect();
    let mut cur: Vec<f32> = alpha.iter().map(|&v| if v { 1. } else { 0. }).collect();
    let mut tmp = vec![0f32; cw * ch];
    for _ in 0..2 {
        for y in 0..ch {
            for x in 0..cw {
                tmp[y * cw + x] = (cur[y * cw + x.saturating_sub(1)]
                    + cur[y * cw + x]
                    + cur[y * cw + (x + 1).min(cw - 1)])
                    / 3.;
            }
        }
        for y in 0..ch {
            for x in 0..cw {
                cur[y * cw + x] = (tmp[y.saturating_sub(1) * cw + x]
                    + tmp[y * cw + x]
                    + tmp[(y + 1).min(ch - 1) * cw + x])
                    / 3.;
            }
        }
    }
    let mask: Vec<u8> = (0..cw * ch)
        .map(|i| {
            if foreign[i] {
                0
            } else if ink_dilated[i] {
                255
            } else {
                (cur[i].clamp(0., 1.) * 255.).round() as u8
            }
        })
        .collect();
    let (mut ax, mut ay, mut bx, mut by) = (cw, ch, 0usize, 0usize);
    for y in 0..ch {
        for x in 0..cw {
            if mask[y * cw + x] > 0 {
                ax = ax.min(x);
                ay = ay.min(y);
                bx = bx.max(x + 1);
                by = by.max(y + 1);
            }
        }
    }
    if ax >= bx || ay >= by {
        return None;
    }
    let mut rgb = Vec::with_capacity((bx - ax) * (by - ay) * 3);
    let mut out_mask = Vec::with_capacity((bx - ax) * (by - ay));
    for y in ay..by {
        for x in ax..bx {
            rgb.extend(recon[y * cw + x].map(|v| v.round().clamp(0., 255.) as u8));
            out_mask.push(mask[y * cw + x]);
        }
    }
    Some(BackgroundPatch {
        left: wx0 as i32 + ax as i32,
        top: wy0 as i32 + ay as i32,
        width: (bx - ax) as u32,
        height: (by - ay) as u32,
        rgb,
        mask: out_mask,
    })
}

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

/// True when `curr` is the same source patch as `prev` under a positive affine luminance
/// transform (`curr = gain * prev + offset`), such as a game uniformly dimming a dialogue box
/// behind a modal scrim while the text layout stays identical.
///
/// Cells that stayed identical are allowed alongside transformed cells so partial dimming still
/// matches when an undimmed menu/choice pill overlaps part of the dialogue text box.
pub fn patch_changed_only_by_luma_transform(prev: &[u8], curr: &[u8]) -> bool {
    if prev.len() != curr.len() || prev.len() < 32 {
        return false;
    }
    const UNCHANGED_DELTA: u8 = 1;
    let changed: Vec<(f64, f64)> = prev
        .iter()
        .zip(curr.iter())
        .filter(|(&p, &c)| p.abs_diff(c) > UNCHANGED_DELTA)
        .map(|(&p, &c)| (p as f64, c as f64))
        .collect();
    if changed.len() < 8 {
        return false;
    }
    let n = changed.len() as f64;
    let mut sum_p = 0.0f64;
    let mut sum_c = 0.0f64;
    let mut sum_pp = 0.0f64;
    let mut sum_pc = 0.0f64;
    for &(pf, cf) in &changed {
        sum_p += pf;
        sum_c += cf;
        sum_pp += pf * pf;
        sum_pc += pf * cf;
    }
    let mean_p = sum_p / n;
    let mean_c = sum_c / n;
    let var_p = sum_pp - n * mean_p * mean_p;
    if var_p < n * 12.0 {
        return false;
    }
    let cov = sum_pc - n * mean_p * mean_c;
    let gain = cov / var_p;
    if !(0.08..=8.0).contains(&gain) {
        return false;
    }
    let offset = mean_c - gain * mean_p;
    if offset.abs() > 180.0 {
        return false;
    }
    let mut sq_err = 0.0f64;
    for &(p, c) in &changed {
        let pred = (gain * p + offset).clamp(0.0, 255.0);
        let err = pred - c;
        sq_err += err * err;
    }
    let rms = (sq_err / n).sqrt();
    let pred_std = (var_p / n).sqrt() * gain;
    let max_rms = (pred_std * 0.30).clamp(9.0, 20.0);
    rms <= max_rms
}

/// True when `curr` is the same source patch as `prev` under an inverted affine luminance
/// transform (`curr = offset - gain * prev`), such as a highlighted choice pill flipping
/// between dark-on-light and light-on-dark while the text layout stays identical.
/// A vanished source or unrelated scene does not preserve the contrast structure, so it
/// fails the fit even when the surrounding border changes polarity.
pub fn patch_changed_only_by_inverted_luma_transform(prev: &[u8], curr: &[u8]) -> bool {
    if prev.len() != curr.len() || prev.len() < 32 {
        return false;
    }
    let n = prev.len() as f64;
    let mut sum_p = 0.0f64;
    let mut sum_c = 0.0f64;
    let mut sum_pp = 0.0f64;
    let mut sum_pc = 0.0f64;
    for (&p, &c) in prev.iter().zip(curr.iter()) {
        let pf = p as f64;
        let cf = c as f64;
        sum_p += pf;
        sum_c += cf;
        sum_pp += pf * pf;
        sum_pc += pf * cf;
    }
    let mean_p = sum_p / n;
    let mean_c = sum_c / n;
    let var_p = sum_pp - n * mean_p * mean_p;
    if var_p < n * 12.0 {
        return false;
    }
    let cov = sum_pc - n * mean_p * mean_c;
    let gain = cov / var_p;
    if !(-2.5..=-0.15).contains(&gain) {
        return false;
    }
    let offset = mean_c - gain * mean_p;
    if !(0.0..=420.0).contains(&offset) {
        return false;
    }
    let mut sq_err = 0.0f64;
    for (&p, &c) in prev.iter().zip(curr.iter()) {
        let pred = (gain * p as f64 + offset).clamp(0.0, 255.0);
        let err = pred - c as f64;
        sq_err += err * err;
    }
    let rms = (sq_err / n).sqrt();
    let pred_std = (var_p / n).sqrt() * gain.abs();
    let max_rms = (pred_std * 0.30).clamp(9.0, 20.0);
    rms <= max_rms
}

pub fn border_ring_matches(prev_sig: &[u8], curr_sig: &[u8]) -> bool {
    if prev_sig.len() != curr_sig.len() || curr_sig.is_empty() {
        return false;
    }
    if border_ring_polarity_delta(prev_sig, curr_sig) != 0 {
        return false;
    }
    let mut active = 0usize;
    let mut diff_sum = 0u32;
    let mut changed_cells = 0usize;
    for (&a, &b) in prev_sig.iter().zip(curr_sig.iter()) {
        if a == 128 || b == 128 {
            continue;
        }
        active += 1;
        let d = a.abs_diff(b);
        diff_sum += d as u32;
        if d > 24 {
            changed_cells += 1;
        }
    }
    active >= 24 && changed_cells < 28 && diff_sum <= 2400
}

/// Detect a high-confidence background polarity flip (e.g. choice highlight bar moving)
/// from two 48x24 border ring signatures where masked cells are encoded as 128.
/// Returns +1 for dark->light, -1 for light->dark, or 0 for no polarity flip.
pub fn border_ring_polarity_delta(prev: &[u8], curr: &[u8]) -> i8 {
    if prev.len() != curr.len() || prev.is_empty() {
        return 0;
    }
    let mut active = 0usize;
    let mut pos_strong = 0usize;
    let mut neg_strong = 0usize;
    let mut signed_sum = 0i64;
    for (&a, &b) in prev.iter().zip(curr.iter()) {
        if a == 128 || b == 128 {
            continue;
        }
        active += 1;
        let delta = b as i16 - a as i16;
        signed_sum += delta as i64;
        if delta >= 42 {
            pos_strong += 1;
        } else if delta <= -42 {
            neg_strong += 1;
        }
    }
    if active < 24 {
        return 0;
    }
    let mean = signed_sum / active as i64;
    if (pos_strong * 100 >= active * 28 || mean >= 38) && pos_strong > neg_strong {
        1
    } else if (neg_strong * 100 >= active * 28 || mean <= -38) && neg_strong > pos_strong {
        -1
    } else {
        0
    }
}

pub fn border_ring_luma_drift(prev: &[u8], curr: &[u8]) -> u8 {
    if prev.len() != curr.len() || prev.is_empty() {
        return 0;
    }
    let mut active = 0usize;
    let mut signed_sum = 0i64;
    for (&a, &b) in prev.iter().zip(curr.iter()) {
        if a == 128 || b == 128 {
            continue;
        }
        active += 1;
        signed_sum += (b as i16 - a as i16) as i64;
    }
    if active < 24 {
        return 0;
    }
    (signed_sum.abs() / active as i64).min(255) as u8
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

    let mut histogram = [0u32; 512];
    let mut sample_bins: Vec<(usize, usize, usize)> = Vec::with_capacity(samples.len());
    for s in &samples {
        let rb = (s.rgb[0] >> 5) as usize;
        let gb = (s.rgb[1] >> 5) as usize;
        let bb = (s.rgb[2] >> 5) as usize;
        histogram[rb * 64 + gb * 8 + bb] += 1;
        sample_bins.push((rb, gb, bb));
    }
    let peak = find_histogram_peak_8x8x8(&histogram);

    let mut peak_sum = [0u32; 3];
    let mut peak_count = 0u32;
    for (s, &(rb, gb, bb)) in samples.iter().zip(sample_bins.iter()) {
        if rb.abs_diff(peak.0) <= 1 && gb.abs_diff(peak.1) <= 1 && bb.abs_diff(peak.2) <= 1 {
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
            ink_rect: None,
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
        let corners_xy = [
            (left, top),
            (right - 1, top),
            (left, bottom - 1),
            (right - 1, bottom - 1),
        ];
        let corner = |(cx, cy): (i32, i32)| -> [u8; 3] {
            let mut closest: Vec<(i64, [u8; 3])> = samples
                .iter()
                .filter(|s| rgb_euclid_sq(s.rgb, bg_rgb) <= 72 * 72)
                .map(|s| {
                    let dx = (s.x - cx) as i64;
                    let dy = (s.y - cy) as i64;
                    (dx * dx + dy * dy, s.rgb)
                })
                .collect();
            closest.sort_unstable_by_key(|item| item.0);
            let colors: Vec<[u8; 3]> = closest.into_iter().take(9).map(|item| item.1).collect();
            rgb_median(&colors).unwrap_or(bg_rgb)
        };
        let top_left = corner(corners_xy[0]);
        let top_right = corner(corners_xy[1]);
        let bottom_left = corner(corners_xy[2]);
        let bottom_right = corner(corners_xy[3]);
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
        let cx = (left + right) / 2;
        let mut probed_left = cx;
        let mut running_left = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut misses_left = 0usize;
        let mut offset = 2;
        while offset <= w / 2 + 640 {
            let x = cx - offset;
            if x < 0 {
                break;
            }
            let points: Vec<(i32, i32)> = ys.iter().map(|&y| (x, y)).collect();
            if probe_samples(&mut running_left, &points) >= 2 {
                probed_left = x;
                misses_left = 0;
            } else {
                misses_left += 1;
                if x < left || misses_left >= 6 {
                    break;
                }
            }
            offset += 2;
        }
        let mut probed_right = cx + 1;
        let mut running_right = [initial[0] as i32, initial[1] as i32, initial[2] as i32];
        let mut misses_right = 0usize;
        let mut offset = 2;
        while offset <= w / 2 + 640 {
            let x = cx + offset - 1;
            if x >= fw {
                break;
            }
            let points: Vec<(i32, i32)> = ys.iter().map(|&y| (x, y)).collect();
            if probe_samples(&mut running_right, &points) >= 2 {
                probed_right = x + 1;
                misses_right = 0;
            } else {
                misses_right += 1;
                if x >= right || misses_right >= 6 {
                    break;
                }
            }
            offset += 2;
        }

        let surf = Rect {
            left: probed_left,
            top: probed_top,
            right: probed_right,
            bottom: probed_bottom,
        };
        let v_slack = (rect.height() / 3).max(16);
        let h_slack = (rect.width() / 6).max(24);
        if probed_top <= rect.top + v_slack
            && probed_bottom >= rect.bottom - v_slack
            && probed_left <= rect.left + h_slack
            && probed_right >= rect.right - h_slack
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

    // Compute pixel-tight foreground ink bounds inside `rect`, clipped to `surface_rect`
    // when detected so backdrop pixels outside a tight pill are never treated as glyph ink.
    // Also sweep up to a small horizontal halo (contiguous ink, stopping at >=6px blank gaps)
    // so OCR-clipped leading/trailing kanji strokes (e.g. left radical of `部`) stay covered
    // without pulling the mask across wide gaps or UI borders.
    let ink_rect = if !busy_background {
        let h_halo = (rect.height() / 3).clamp(8, 28);
        let expanded = Rect {
            left: (rect.left - h_halo).max(0),
            top: rect.top,
            right: (rect.right + h_halo).min(fw),
            bottom: rect.bottom,
        };
        let scan = if let Some(surf) = surface_rect {
            let sl = expanded.left.max(surf.left + 1);
            let st = expanded.top.max(surf.top + 1);
            let sr = expanded.right.min(surf.right - 1);
            let sb = expanded.bottom.min(surf.bottom - 1);
            if sr > sl + 4 && sb > st + 4 {
                Rect {
                    left: sl,
                    top: st,
                    right: sr,
                    bottom: sb,
                }
            } else {
                rect
            }
        } else {
            expanded
        };
        let sw = (scan.right - scan.left) as usize;
        let sh = (scan.bottom - scan.top) as usize;
        let step = if sw * sh > 120_000 { 2usize } else { 1usize };
        let mut col_hits = vec![0u16; sw];
        let mut row_hits = vec![0u16; sh];
        let rw_f = (rect.width() - 1).max(1) as f32;
        let rh_f = (rect.height() - 1).max(1) as f32;
        let corner_inset = surface_rect
            .map(|surf| (surf.height() / 5).clamp(4, 16))
            .unwrap_or(0);
        let row_x_min = surface_rect
            .map(|surf| (surf.left + corner_inset).max(rect.left))
            .unwrap_or(rect.left);
        let row_x_max = surface_rect
            .map(|surf| (surf.right - corner_inset).min(rect.right))
            .unwrap_or(rect.right);
        let mut y = scan.top;
        while y < scan.bottom {
            let ry = (y - scan.top) as usize;
            let v = ((y - rect.top) as f32 / rh_f).clamp(0.0, 1.0);
            let mut x = scan.left;
            while x < scan.right {
                let c = sample_at(x, y);
                let bg = match bg_gradient {
                    Some(g) => g.sample(((x - rect.left) as f32 / rw_f).clamp(0.0, 1.0), v),
                    None => bg_rgb,
                };
                if rgb_chebyshev(c, bg) > 32 && rgb_euclid_sq(c, bg) >= 42 * 42 {
                    col_hits[(x - scan.left) as usize] =
                        col_hits[(x - scan.left) as usize].saturating_add(1);
                    if x >= row_x_min && x < row_x_max {
                        row_hits[ry] = row_hits[ry].saturating_add(1);
                    }
                }
                x += step as i32;
            }
            y += step as i32;
        }
        let min_col_hits: u16 = if step == 1 { 2 } else { 1 };
        let min_row_hits: u16 = if step == 1 { 4 } else { 2 };
        let core_l = (row_x_min - scan.left).clamp(0, sw as i32) as usize;
        let core_r = (row_x_max - scan.left).clamp(core_l as i32, sw as i32) as usize;
        let core_first_x = (core_l..core_r).find(|&i| col_hits[i] >= min_col_hits);
        let core_last_x = (core_l..core_r).rev().find(|&i| col_hits[i] >= min_col_hits);
        let first_x = core_first_x.map(|mut fx| {
            let max_gap = (6 / step).max(1);
            let mut gap = 0usize;
            let mut i = fx;
            while i > 0 {
                i -= 1;
                if col_hits[i] >= min_col_hits {
                    fx = i;
                    gap = 0;
                } else {
                    gap += 1;
                    if gap > max_gap {
                        break;
                    }
                }
            }
            fx
        });
        let last_x = core_last_x.map(|mut lx| {
            let max_gap = (6 / step).max(1);
            let mut gap = 0usize;
            let mut i = lx;
            while i + 1 < sw {
                i += 1;
                if col_hits[i] >= min_col_hits {
                    lx = i;
                    gap = 0;
                } else {
                    gap += 1;
                    if gap > max_gap {
                        break;
                    }
                }
            }
            lx
        });
        let first_y = row_hits.iter().position(|&h| h >= min_row_hits);
        let last_y = row_hits.iter().rposition(|&h| h >= min_row_hits);
        match (first_x, last_x, first_y, last_y) {
            (Some(fx), Some(lx), Some(fy), Some(ly)) if lx >= fx + 4 && ly >= fy + 4 => Some(Rect {
                left: scan.left + fx as i32,
                top: scan.top + fy as i32,
                right: (scan.left + lx as i32 + step as i32).min(scan.right),
                bottom: (scan.top + ly as i32 + step as i32).min(scan.bottom),
            }),
            _ => None,
        }
    } else {
        None
    };

    Some(TextBlockStyle {
        bg_rgba: [bg_rgb[0], bg_rgb[1], bg_rgb[2], 255],
        bg_gradient,
        fg_rgb,
        outline_rgba,
        surface_rect,
        ink_rect,
        centered_in_surface,
        busy_background,
    })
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

#[cfg(test)]
fn underlay_signature_changed(prev: &[u8], curr: &[u8]) -> bool {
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

pub fn underlay_cell_coverage(rect: Rect, patch: Option<&BackgroundPatch>) -> Vec<u8> {
    let mut out = vec![1; 48 * 16];
    let Some(p) = patch else { return out };
    let left = rect.left.max(0);
    let top = rect.top.max(0);
    let right = rect.right.max(left + 1);
    let bottom = rect.bottom.max(top + 1);
    let cw = (right - left) as f64;
    let ch = (bottom - top) as f64;
    for sy in 0..16 {
        let cy = top + (((sy as f64 + 0.5) * ch) / 16.0).floor() as i32;
        for sx in 0..48 {
            let cx = left + (((sx as f64 + 0.5) * cw) / 48.0).floor() as i32;
            let mut opaque = true;
            'neighborhood: for dy in -1..=1 {
                let y = (cy + dy).clamp(top, bottom - 1);
                for dx in -1..=1 {
                    let x = (cx + dx).clamp(left, right - 1);
                    let px = x - p.left;
                    let py = y - p.top;
                    if px < 0
                        || py < 0
                        || px >= p.width as i32
                        || py >= p.height as i32
                        || p.mask[py as usize * p.width as usize + px as usize] < 255
                    {
                        opaque = false;
                        break 'neighborhood;
                    }
                }
            }
            out[(sy * 48 + sx) as usize] = u8::from(opaque);
        }
    }
    out
}

pub fn underlay_signature_changed_masked(prev: &[u8], curr: &[u8], covered: &[u8]) -> bool {
    if prev.len() != curr.len() || prev.len() % 6 != 0 || covered.len() != prev.len() / 6 {
        return true;
    }
    let (mut opaque_strong, mut transparent_strong) = (0, 0);
    let mut covered_total = 0usize;
    let mut covered_changed = 0usize;
    let mut covered_max_delta = 0u16;
    for (i, (a, b)) in prev.chunks_exact(6).zip(curr.chunks_exact(6)).enumerate() {
        let mut max_d = 0u16;
        let mut lo_changed = 0u8;
        let mut hi_changed = 0u8;
        for c in 0..3 {
            let dl = a[c].abs_diff(b[c]) as u16;
            let dh = a[c + 3].abs_diff(b[c + 3]) as u16;
            max_d = max_d.max(dl).max(dh);
            if dl > 0 {
                lo_changed += 1;
            }
            if dh > 0 {
                hi_changed += 1;
            }
        }
        if covered[i] == 0 {
            let luma_lo_d = rgb_to_luma(a[0], a[1], a[2])
                .abs_diff(rgb_to_luma(b[0], b[1], b[2]));
            let luma_hi_d = rgb_to_luma(a[3], a[4], a[5])
                .abs_diff(rgb_to_luma(b[3], b[4], b[5]));
            if luma_lo_d.max(luma_hi_d) >= 18 || max_d >= 48 {
                transparent_strong += 1;
            }
        } else {
            covered_total += 1;
            if max_d > 0 {
                covered_changed += 1;
            }
            covered_max_delta = covered_max_delta.max(max_d);
            if max_d >= 2 || lo_changed >= 2 || hi_changed >= 2 {
                opaque_strong += 1;
            }
        }
    }
    // A broad, uniform 1-3 LSB drift across most covered cells is compositor /
    // video-decode noise, not replaced dialogue text. Real same-box text
    // progression only flips a localized subset of cells (the glyphs), while a
    // genuine dim/fade changes covered cells by much more than a few LSB.
    let broad_uniform_covered_drift = covered_total >= 8
        && covered_changed * 100 >= covered_total * 60
        && covered_max_delta <= 4;
    (!broad_uniform_covered_drift && opaque_strong >= 8) || transparent_strong >= 8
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
        let sampled = sample_text_block_style(&frame, Rect::from_xywh(20, 25, 50, 20)).map(|s| s.bg_rgba);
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

    fn test_frame(
        width: usize,
        height: usize,
        mut color: impl FnMut(usize, usize) -> [u8; 3],
    ) -> Frame {
        let mut rgb = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                rgb.extend_from_slice(&color(x, y));
            }
        }
        Frame::new(width as u32, height as u32, rgb)
    }

    fn patch_pixel(patch: &BackgroundPatch, x: usize, y: usize) -> Option<([u8; 3], u8)> {
        let px = x as i32 - patch.left;
        let py = y as i32 - patch.top;
        if px < 0 || py < 0 || px >= patch.width as i32 || py >= patch.height as i32 {
            return None;
        }
        let i = py as usize * patch.width as usize + px as usize;
        Some((
            [patch.rgb[i * 3], patch.rgb[i * 3 + 1], patch.rgb[i * 3 + 2]],
            patch.mask[i],
        ))
    }

    #[test]
    fn background_patch_reconstructs_nonlinear_gradient_and_keeps_blank_area_clear() {
        let frame = test_frame(120, 72, |x, _| {
            let t = x as f32 / 119.0;
            let v = (40.0 + 34.0 * t * t).round() as u8;
            [v, v + 2, v + 4]
        });
        let mut frame = frame;
        for y in 29..35 {
            for x in 25..87 {
                if (x / 5 + y / 2) % 2 == 0 {
                    let i = (y * 120 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[250, 250, 250]);
                }
            }
        }
        let patch =
            sample_background_patch(&frame, Rect::from_xywh(18, 24, 82, 16)).expect("text patch");
        for y in 24..40 {
            for x in 96..100 {
                assert_eq!(patch_pixel(&patch, x, y).map(|v| v.1).unwrap_or(0), 0);
            }
        }
        for y in 29..35 {
            for x in 25..87 {
                let i = (y * 120 + x) * 3;
                if frame.rgb[i] == 250 {
                    let (rgb, alpha) = patch_pixel(&patch, x, y).expect("ink lies in patch");
                    if alpha == 255 {
                        let t = x as f32 / 119.0;
                        let true_v = (40.0 + 34.0 * t * t).round() as i16;
                        for channel in 0..3 {
                            let expected = true_v + channel as i16 * 2;
                            assert!(
                                (rgb[channel] as i16 - expected).abs() <= 3,
                                "reconstruction at {x},{y}: {rgb:?}, expected channel {channel}={expected}"
                            );
                        }
                    }
                }
            }
        }
        for y in 29..35 {
            for x in [24usize, 88usize] {
                if let Some((rgb, alpha)) = patch_pixel(&patch, x, y) {
                    if alpha == 0 {
                        let t = x as f32 / 119.0;
                        let truth = (40.0 + 34.0 * t * t).round() as i16;
                        for channel in 0..3 {
                            let expected = truth + channel as i16 * 2;
                            assert!((rgb[channel] as i16 - expected).abs() <= 1);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn background_patch_keeps_foreign_olive_surface_out_of_orange_banner() {
        let frame = test_frame(100, 72, |x, y| {
            if y >= 47 {
                [78, 82, 38]
            } else if y > 33 && x < 8 + (y - 34) * 2 {
                [78, 82, 38]
            } else {
                [225, 112, 28]
            }
        });
        let mut frame = frame;
        for y in 37..44 {
            for x in 23..76 {
                if (x / 4 + y / 2) % 2 == 0 {
                    let i = (y * 100 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[22, 20, 12]);
                }
            }
        }
        let patch = sample_background_patch(&frame, Rect::from_xywh(15, 34, 76, 14))
            .expect("banner text patch");
        let mut erased = false;
        for y in 37..44 {
            for x in 23..76 {
                let i = (y * 100 + x) * 3;
                if frame.rgb[i] == 22 {
                    if let Some((rgb, mask)) = patch_pixel(&patch, x, y) {
                        if mask >= 200 {
                            erased = true;
                            assert!(
                                rgb[0] > 120 && rgb[1] > 70 && rgb[2] < 60,
                                "foreign surface leaked into reconstruction: {rgb:?}"
                            );
                        }
                    }
                }
            }
        }
        assert!(erased, "dark kanji should be erased");
        for y in 48..65 {
            for x in 15..91 {
                if let Some((_, mask)) = patch_pixel(&patch, x, y) {
                    assert_eq!(mask, 0, "olive surface leaked into banner patch at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn background_patch_erases_outlined_text_on_busy_cg_and_keeps_coverage_local() {
        let frame = test_frame(128, 80, |x, y| match ((x / 32 + y / 40) % 4) as u8 {
            0 => [35, 75, 145],
            1 => [150, 45, 62],
            2 => [48, 132, 72],
            _ => [154, 126, 38],
        });
        let mut frame = frame;
        for y in 33..45 {
            for x in 38..90 {
                let i = (y * 128 + x) * 3;
                if (x + y) % 6 == 0 {
                    frame.rgb[i..i + 3].copy_from_slice(&[15, 15, 18]);
                } else if (x / 7 + y / 3) % 2 == 0 {
                    frame.rgb[i..i + 3].copy_from_slice(&[248, 248, 246]);
                }
            }
        }
        let patch = sample_background_patch(&frame, Rect::from_xywh(32, 29, 64, 20))
            .expect("busy scene patch");
        assert!(patch.mask.iter().any(|&v| v >= 200));
        assert!(
            patch.width < 96 && patch.height < 48,
            "patch bounds should stay local: {}x{}",
            patch.width,
            patch.height
        );
        for y in 33..45 {
            for x in 38..90 {
                let i = (y * 128 + x) * 3;
                let is_text = frame.rgb[i] == 248 || frame.rgb[i] == 15;
                if is_text {
                    if let Some((rgb, mask)) = patch_pixel(&patch, x, y) {
                        if mask >= 200 {
                            assert_ne!(rgb, frame.rgb[i..i + 3]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn background_patch_preserves_red_pillar_behind_white_text() {
        let mut frame = test_frame(160, 96, |_, y| {
            [220, (115 + y / 4) as u8, (165 + y / 6) as u8]
        });
        for y in 0..96 {
            for x in 58..102 {
                let i = (y * 160 + x) * 3;
                frame.rgb[i..i + 3].copy_from_slice(&[176, 24, 38]);
            }
        }
        for (y0, y1) in [(31, 38), (50, 57)] {
            for y in y0..y1 {
                for x in 76..86 {
                    if (x / 5 + y / 2) % 3 != 0 {
                        let i = (y * 160 + x) * 3;
                        frame.rgb[i..i + 3].copy_from_slice(&[250, 249, 246]);
                    }
                }
            }
        }
        let patch = sample_background_patch(&frame, Rect::from_xywh(20, 26, 120, 38))
            .expect("NVL text patch");
        let y_gap = 44;
        for x in 62..98 {
            let i = (y_gap as usize * 160 + x) * 3;
            let source = [frame.rgb[i], frame.rgb[i + 1], frame.rgb[i + 2]];
            assert!(source[0] > 110 && source[1] < 60);
            if let Some((rgb, mask)) = patch_pixel(&patch, x, y_gap) {
                assert!(
                    mask == 0 || (rgb[0] > 110 && rgb[1] < 60),
                    "pillar pixel changed: {rgb:?}, mask={mask}"
                );
            }
        }
        let mut erased = false;
        for y in [33usize, 34, 35, 52, 53, 54] {
            for x in 62..98 {
                let i = (y * 160 + x) * 3;
                if frame.rgb[i] == 250 {
                    if let Some((rgb, mask)) = patch_pixel(&patch, x, y) {
                        if mask >= 200 {
                            erased = true;
                            assert!(
                                rgb[0] > 110 && rgb[1] < 60,
                                "text over pillar was not reconstructed as red: {rgb:?}"
                            );
                        }
                    }
                }
            }
        }
        assert!(erased, "white strokes crossing the pillar should be erased");
    }

    #[test]
    fn underlay_coverage_requires_full_3x3_opaque_mask_and_rejects_single_channel_lsb_drift() {
        let rect = Rect::from_xywh(0, 0, 48, 16);
        let mut mask = vec![128u8; 48 * 16];
        for y in 1..=3 {
            for x in 1..=3 {
                mask[y * 48 + x] = 255;
            }
        }
        mask[5 * 48 + 10] = 255;
        mask[4 * 48 + 9] = 0;
        mask[8 * 48 + 20] = 220;
        assert_eq!(underlay_cell_coverage(rect, None), vec![1u8; 48 * 16]);
        for y in 7..=9 {
            for x in 19..=21 {
                mask[y * 48 + x] = 220;
            }
        }
        let patch = BackgroundPatch {
            left: 0,
            top: 0,
            width: 48,
            height: 16,
            rgb: vec![0u8; 48 * 16 * 3],
            mask,
        };
        let covered = underlay_cell_coverage(rect, Some(&patch));
        let ones: Vec<usize> = covered
            .iter()
            .enumerate()
            .filter(|(_, &v)| v == 1)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(ones, vec![2 * 48 + 2]);
        assert_eq!(covered[5 * 48 + 10], 0);
        assert_eq!(covered[8 * 48 + 20], 0);
        assert_eq!(covered[0], 0);

        let prev = vec![100u8; 48 * 16 * 6];
        let all_covered = vec![1u8; 48 * 16];
        let mut single_lsb = prev.clone();
        for i in 0..48 * 16 {
            single_lsb[i * 6] += 1;
        }
        assert!(!underlay_signature_changed_masked(
            &prev,
            &single_lsb,
            &all_covered
        ));
        let mut hi_multi_channel = prev.clone();
        for i in 0..10 {
            hi_multi_channel[i * 6 + 3] += 1;
            hi_multi_channel[i * 6 + 4] += 1;
        }
        assert!(underlay_signature_changed_masked(
            &prev,
            &hi_multi_channel,
            &all_covered
        ));

        // Broad uniform covered drift of 1-3 LSB across most cells is compositor noise,
        // not replaced dialogue text.
        let mut two_channels = prev.clone();
        for i in 0..48 * 16 {
            two_channels[i * 6] += 1;
            two_channels[i * 6 + 1] += 1;
        }
        assert!(!underlay_signature_changed_masked(
            &prev,
            &two_channels,
            &all_covered
        ));

        let mut single_channel_two = prev.clone();
        for i in 0..48 * 16 {
            single_channel_two[i * 6 + 2] += 2;
        }
        assert!(!underlay_signature_changed_masked(
            &prev,
            &single_channel_two,
            &all_covered
        ));

        // Localized multi-channel 1-LSB edits (glyph progression under alpha 254) still trip.
        let mut localized_two_channels = prev.clone();
        for i in 0..12 {
            localized_two_channels[i * 6] += 1;
            localized_two_channels[i * 6 + 1] += 1;
        }
        assert!(underlay_signature_changed_masked(
            &prev,
            &localized_two_channels,
            &all_covered
        ));

        // A broad strong dim/fade must still be detected.
        let mut broad_dim = prev.clone();
        for i in 0..48 * 16 {
            for c in 0..6 {
                broad_dim[i * 6 + c] += 18;
            }
        }
        assert!(underlay_signature_changed_masked(
            &prev,
            &broad_dim,
            &all_covered
        ));
    }

    #[test]
    fn underlay_masked_detects_localized_covered_shift_and_text_but_ignores_uncovered_shimmer_and_broad_drift() {
        let prev = vec![100u8; 24 * 6];
        let mut localized_shift = prev.clone();
        for cell in 0..8 {
            for c in 0..6 {
                localized_shift[cell * 6 + c] += 1;
            }
        }
        assert!(underlay_signature_changed_masked(
            &prev,
            &localized_shift,
            &[1; 24]
        ));

        let mut broad_drift = prev.clone();
        for cell in 0..24 {
            for c in 0..6 {
                broad_drift[cell * 6 + c] += 2;
            }
        }
        assert!(
            !underlay_signature_changed_masked(&prev, &broad_drift, &[1; 24]),
            "uniform 2-LSB drift across every covered cell is compositor noise, not new dialogue"
        );

        let mut shimmer = prev.clone();
        for cell in 0..8 {
            for c in 0..6 {
                shimmer[cell * 6 + c] += 2;
            }
        }
        assert!(!underlay_signature_changed_masked(
            &prev, &shimmer, &[0; 24]
        ));
        let mut new_text = prev.clone();
        for cell in 0..8 {
            for c in 0..6 {
                new_text[cell * 6 + c] += 18;
            }
        }
        assert!(underlay_signature_changed_masked(
            &prev, &new_text, &[0; 24]
        ));
    }

    #[test]
    fn underlay_masked_ignores_translucent_blue_wave_chroma_drift_but_detects_real_text() {
        let mut prev = vec![0u8; 48 * 16 * 6];
        for cell in 0..(48 * 16) {
            prev[cell * 6..cell * 6 + 3].copy_from_slice(&[41, 48, 82]);
            prev[cell * 6 + 3..cell * 6 + 6].copy_from_slice(&[51, 49, 142]);
        }
        let uncovered = vec![0u8; 48 * 16];

        let mut blue_wave = prev.clone();
        for cell in 0..96 {
            blue_wave[cell * 6..cell * 6 + 3].copy_from_slice(&[45, 46, 110]);
            blue_wave[cell * 6 + 3..cell * 6 + 6].copy_from_slice(&[47, 47, 121]);
        }
        assert!(
            !underlay_signature_changed_masked(&prev, &blue_wave, &uncovered),
            "translucent blue wave chroma drift (delta B <= 28, delta luma <= 5) must not trip uncovered underlay"
        );

        let mut iso_luma_chroma_text = prev.clone();
        for cell in 0..8 {
            iso_luma_chroma_text[cell * 6 + 3..cell * 6 + 6].copy_from_slice(&[51, 49, 196]);
        }
        assert!(
            underlay_signature_changed_masked(&prev, &iso_luma_chroma_text, &uncovered),
            "strong high-chroma glyph appearance must still trip uncovered underlay"
        );
    }

    #[test]
    fn background_patch_sweeps_clipped_leading_and_trailing_jp_without_crossing_ui_border() {
        // Coherent white choice pill (x=14..260, y=10..54) inside dark scene, with a solid dark UI border at x=260..280.
        // Tight OCR rect is x=48..180, y=18..46:
        // - Clipped leading stroke at x=42..45 (6px left of OCR box)
        // - Extra trailing JP strokes at x=186..208 (28px right of OCR box)
        let mut frame = test_frame(280, 64, |x, y| {
            if (14..260).contains(&x) && (10..54).contains(&y) {
                [242, 240, 236]
            } else {
                [18, 22, 30]
            }
        });
        let draw_glyph = |f: &mut Frame, gx: usize| {
            for y in 22..42 {
                for x in gx..(gx + 4) {
                    let i = (y * 280 + x) * 3;
                    f.rgb[i..i + 3].copy_from_slice(&[24, 24, 28]);
                }
            }
        };
        // Clipped leading stroke just left of OCR rect
        draw_glyph(&mut frame, 42);
        // Core strokes inside OCR rect
        for gx in (54..176).step_by(14) {
            draw_glyph(&mut frame, gx);
        }
        // Extra trailing JP strokes to the right of tight OCR rect
        draw_glyph(&mut frame, 186);
        draw_glyph(&mut frame, 198);

        let patch = sample_background_patch(&frame, Rect::from_xywh(48, 18, 132, 28))
            .expect("coherent pill patch");

        // Clipped leading stroke must be masked and reconstructed as white pill
        let (lead_rgb, lead_mask) = patch_pixel(&patch, 43, 30).expect("leading stroke in patch");
        assert!(
            lead_mask >= 200,
            "clipped leading stroke must be masked; got mask={lead_mask}"
        );
        assert!(
            lead_rgb[0] >= 235 && lead_rgb[1] >= 233 && lead_rgb[2] >= 229,
            "leading stroke must reconstruct as pill bg; got {lead_rgb:?}"
        );

        // Extra trailing JP stroke must be masked and reconstructed as white pill
        let (trail_rgb, trail_mask) =
            patch_pixel(&patch, 199, 30).expect("trailing stroke in patch");
        assert!(
            trail_mask >= 200,
            "extra trailing JP stroke must be masked; got mask={trail_mask}"
        );
        assert!(
            trail_rgb[0] >= 235 && trail_rgb[1] >= 233 && trail_rgb[2] >= 229,
            "trailing stroke must reconstruct as pill bg; got {trail_rgb:?}"
        );

        // Blank area well past the trailing JP must stay transparent
        if let Some((_, blank_mask)) = patch_pixel(&patch, 224, 30) {
            assert_eq!(blank_mask, 0, "blank pill tail must stay transparent");
        }
        // Solid dark UI border outside the pill must never be masked
        if let Some((_, border_mask)) = patch_pixel(&patch, 262, 30) {
            assert_eq!(border_mask, 0, "solid UI border must not be masked");
        }
    }

    #[test]
    fn border_ring_polarity_delta_detects_opposite_highlight_flips() {
        let dark = vec![28u8; 48 * 24];
        let light = vec![232u8; 48 * 24];
        assert_eq!(border_ring_polarity_delta(&dark, &light), 1);
        assert_eq!(border_ring_polarity_delta(&light, &dark), -1);
        assert_eq!(border_ring_polarity_delta(&dark, &dark), 0);
        // Subtle 10-luma shimmer must not register as a polarity flip
        let shimmer = vec![38u8; 48 * 24];
        assert_eq!(border_ring_polarity_delta(&dark, &shimmer), 0);
    }

    #[test]
    fn background_patch_sweeps_tall_clipped_leading_kanji_with_ascender_and_85pct_stroke() {
        // Light gray choice pill at x=20..270, y=10..54 on dark background.
        let mut frame = test_frame(300, 64, |x, y| {
            if (20..270).contains(&x) && (10..54).contains(&y) {
                [232, 232, 232]
            } else {
                [18, 22, 30]
            }
        });
        // Core OCR rect is x=52..180, y=18..46 (height=28).
        // Draw tall clipped leading kanji stroke 11px left of OCR rect (x=40..44) with
        // 85% vertical stroke height and a 1px ascender touching cy0-1 (y=17..42).
        for y in 17..42 {
            for x in 40..44 {
                let i = (y * 300 + x) * 3;
                frame.rgb[i..i + 3].copy_from_slice(&[24, 24, 28]);
            }
        }
        // Core strokes inside OCR rect
        for gx in (56..172).step_by(14) {
            for y in 20..44 {
                for x in gx..(gx + 4) {
                    let i = (y * 300 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[24, 24, 28]);
                }
            }
        }

        let patch = sample_background_patch(&frame, Rect::from_xywh(52, 18, 128, 28))
            .expect("coherent pill patch");

        let (lead_rgb, lead_mask) =
            patch_pixel(&patch, 41, 30).expect("clipped leading kanji must be inside patch");
        assert!(
            lead_mask >= 200,
            "tall clipped leading kanji with 1px ascender must be masked; got mask={lead_mask}"
        );
        assert!(
            lead_rgb[0] >= 224 && lead_rgb[1] >= 224 && lead_rgb[2] >= 224,
            "masked leading kanji must reconstruct as light pill bg; got {lead_rgb:?}"
        );

        // Real dark UI border outside the pill must never be masked.
        if let Some((_, border_mask)) = patch_pixel(&patch, 16, 30) {
            assert_eq!(border_mask, 0, "solid UI border at x=16 must not be masked");
        }
    }

    #[test]
    fn background_patch_sweeps_leading_narration_cursor_across_space_gap() {
        // Dark P4G narration box (x=20..340, y=10..62) on bright scene background.
        // Core OCR rect is x=100..280, y=18..50 (height=32), starting at `菜々子だけだ。`.
        // Leading `>` narration cursor sits 28px to the left at x=58..72 (width=14).
        let mut frame = test_frame(360, 72, |x, y| {
            if (20..340).contains(&x) && (10..62).contains(&y) {
                [22, 24, 30]
            } else {
                [210, 215, 220]
            }
        });
        // Draw `>` chevron at x=58..72, y=24..44
        for step in 0..10usize {
            for dy in 0..3usize {
                let x = 58 + step;
                let y_top = 24 + step + dy;
                let y_bot = 42 - step + dy;
                for y in [y_top, y_bot] {
                    let i = (y * 360 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[242, 244, 248]);
                }
            }
        }
        // Core text strokes inside OCR rect
        for gx in (104..272).step_by(18) {
            for y in 22..46 {
                for x in gx..(gx + 5) {
                    let i = (y * 360 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[242, 244, 248]);
                }
            }
        }

        let patch = sample_background_patch(&frame, Rect::from_xywh(100, 18, 180, 32))
            .expect("narration box patch");

        let (cursor_rgb, cursor_mask) = patch_pixel(&patch, 64, 31)
            .expect("leading narration cursor must be covered by patch");
        assert!(
            cursor_mask >= 200,
            "leading `>` narration cursor across space gap must be masked; got mask={cursor_mask}"
        );
        assert!(
            cursor_rgb[0] <= 34 && cursor_rgb[1] <= 36 && cursor_rgb[2] <= 42,
            "masked `>` cursor must reconstruct as dark narration box bg; got {cursor_rgb:?}"
        );
        if let Some((_, border_mask)) = patch_pixel(&patch, 15, 34) {
            assert_eq!(
                border_mask, 0,
                "bright scene outside narration box must not be masked"
            );
        }
    }

    #[test]
    fn background_patch_does_not_sweep_distant_wide_text_column_on_left() {
        let mut frame = test_frame(360, 72, |x, y| {
            if (10..350).contains(&x) && (10..62).contains(&y) {
                [22, 24, 30]
            } else {
                [210, 215, 220]
            }
        });
        // Wide unrelated text column at x=22..72 (50px wide > marker_max_w) 28px left of OCR rect
        for y in 24..44 {
            for x in 22..72 {
                let i = (y * 360 + x) * 3;
                frame.rgb[i..i + 3].copy_from_slice(&[242, 244, 248]);
            }
        }
        for gx in (104..272).step_by(18) {
            for y in 22..46 {
                for x in gx..(gx + 5) {
                    let i = (y * 360 + x) * 3;
                    frame.rgb[i..i + 3].copy_from_slice(&[242, 244, 248]);
                }
            }
        }

        let patch = sample_background_patch(&frame, Rect::from_xywh(100, 18, 180, 32))
            .expect("patch");
        if let Some((_, col_mask)) = patch_pixel(&patch, 50, 34) {
            assert_eq!(
                col_mask, 0,
                "wide unrelated text column on the left must not be swept as a narration cursor"
            );
        }
    }

    #[test]
    fn fuzz_border_ring_luma_drift_and_polarity_invariants() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        assert_eq!(border_ring_luma_drift(&[], &[]), 0);
        assert_eq!(border_ring_luma_drift(&[10; 10], &[20; 12]), 0);
        assert_eq!(border_ring_luma_drift(&[20; 23], &[50; 23]), 0);

        for case in 0..2000usize {
            let len = match case % 5 {
                0 => 0,
                1 => (next_u64() % 30) as usize,
                _ => 48 * 24,
            };
            let mut a = vec![0u8; len];
            let mut b = vec![0u8; len];
            for i in 0..len {
                let r = next_u64();
                a[i] = if r & 7 == 0 { 128 } else { (r >> 8) as u8 };
                let r2 = next_u64();
                b[i] = if r2 & 7 == 0 { 128 } else { (r2 >> 8) as u8 };
            }
            assert_eq!(border_ring_luma_drift(&a, &a), 0);
            assert_eq!(
                border_ring_luma_drift(&a, &b),
                border_ring_luma_drift(&b, &a)
            );
            assert_eq!(
                border_ring_polarity_delta(&a, &b),
                -border_ring_polarity_delta(&b, &a)
            );
        }

        for shift in [0u8, 1, 5, 6, 11, 25, 60] {
            let base = vec![140u8; 48 * 24];
            let shifted = vec![140u8.saturating_add(shift); 48 * 24];
            assert_eq!(border_ring_luma_drift(&base, &shifted), shift);
            assert_eq!(border_ring_luma_drift(&shifted, &base), shift);
        }

        let base = vec![180u8; 48 * 24];
        let mut noisy = base.clone();
        for (i, px) in noisy.iter_mut().enumerate() {
            *px = if i % 2 == 0 { 184 } else { 176 };
        }
        assert_eq!(border_ring_luma_drift(&base, &noisy), 0);
    }

    #[test]
    fn luma_transform_detection_accepts_uniform_dimming_and_rejects_layout_changes() {
        let base: Vec<u8> = (0..256)
            .map(|i| (((i * 37 + 17) % 160) + 40) as u8)
            .collect();
        let dimmed: Vec<u8> = base
            .iter()
            .map(|&p| (p as f64 * 0.55).round() as u8)
            .collect();
        assert!(patch_changed_only_by_luma_transform(&base, &dimmed));
        assert!(patch_changed_only_by_luma_transform(&dimmed, &base));

        let changed_layout: Vec<u8> = (0..256)
            .map(|i| if (i / 2) % 2 == 0 { 240 } else { 20 })
            .collect();
        assert!(!patch_changed_only_by_luma_transform(
            &base,
            &changed_layout
        ));
        assert!(!patch_changed_only_by_luma_transform(
            &[100; 256],
            &[55; 256]
        ));

        let deep_dim: Vec<u8> = base
            .iter()
            .map(|&p| ((p as f64 * 0.2).round() as u8).max(1))
            .collect();
        assert!(patch_changed_only_by_luma_transform(&base, &deep_dim));
        assert!(
            patch_changed_only_by_luma_transform(&deep_dim, &base),
            "restoring from a deep dim (5x gain) must be recognized as the same layout"
        );

        let mut partially_dimmed = dimmed.clone();
        for i in 0..96 {
            partially_dimmed[i] = base[i];
        }
        assert!(
            patch_changed_only_by_luma_transform(&base, &partially_dimmed),
            "partial dimming with an undimmed overlapping menu region must still match"
        );

        let mut mixed_layout = base.clone();
        for i in (0..64).step_by(2) {
            mixed_layout[i] = 200;
            mixed_layout[i + 1] = 30;
        }
        assert!(
            !patch_changed_only_by_luma_transform(&base, &mixed_layout),
            "layout changes mixed with untouched cells must be rejected"
        );
    }

    #[test]
    fn inverted_luma_transform_detection_accepts_highlight_flip_and_rejects_fades() {
        let base: Vec<u8> = (0..256)
            .map(|i| match (i / 3) % 4 {
                0 | 2 => 45,
                1 => 235,
                _ => 120,
            })
            .collect();
        let inverted: Vec<u8> = base
            .iter()
            .map(|&p| (289.0 - 1.084 * p as f64).round().clamp(0.0, 255.0) as u8)
            .collect();
        assert!(patch_changed_only_by_inverted_luma_transform(
            &base, &inverted
        ));
        assert!(patch_changed_only_by_inverted_luma_transform(
            &inverted, &base
        ));

        let dimmed: Vec<u8> = base
            .iter()
            .map(|&p| (p as f64 * 0.55).round() as u8)
            .collect();
        assert!(!patch_changed_only_by_inverted_luma_transform(
            &base, &dimmed
        ));

        let layout_changed: Vec<u8> = (0..256)
            .map(|i| if (i / 2) % 2 == 0 { 240 } else { 20 })
            .collect();
        assert!(!patch_changed_only_by_inverted_luma_transform(
            &base,
            &layout_changed
        ));

        // Vanished text fading to a uniform bright scene must not look like an inverted pill.
        assert!(!patch_changed_only_by_inverted_luma_transform(
            &base,
            &[250; 256]
        ));
        assert!(!patch_changed_only_by_inverted_luma_transform(
            &[250; 256],
            &base
        ));
    }
}


