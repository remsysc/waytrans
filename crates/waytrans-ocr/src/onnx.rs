use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use libloading::Library;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result, WaytransError};

const DET_MAX_SIDE: u32 = 960;
const DET_PROB_THRESHOLD: f32 = 0.3;
const REC_TARGET_HEIGHT: u32 = 48;
const REC_MAX_WIDTH: u32 = 640;
const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

const DEFAULT_DET_URL: &str =
    "https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx";
const DEFAULT_REC_URL: &str =
    "https://huggingface.co/breezedeus/cnocr-ppocr-japan_PP-OCRv3/resolve/main/japan_PP-OCRv3_rec_infer.onnx";
const DEFAULT_DICT_URL: &str =
    "https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/main/ppocr/utils/dict/japan_dict.txt";

/// Paths to the ONNX scene-text detector (`det.onnx`), recognizer (`rec.onnx`), and character dictionary (`dict.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnnxModelPaths {
    pub det_model: PathBuf,
    pub rec_model: PathBuf,
    pub dict_file: PathBuf,
}

impl OnnxModelPaths {
    pub fn from_dir(dir: &Path) -> Self {
        Self {
            det_model: dir.join("det.onnx"),
            rec_model: dir.join("rec.onnx"),
            dict_file: dir.join("dict.txt"),
        }
    }

    pub fn default_dir() -> PathBuf {
        if let Ok(p) = std::env::var("WAYTRANS_ONNX_MODEL_DIR") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
        dirs::data_local_dir()
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("/tmp"))
                    .join(".local/share")
            })
            .join("waytrans")
            .join("models")
            .join("onnx")
    }

    pub fn validate(&self) -> Result<()> {
        let mut missing = Vec::new();
        for (label, path) in [
            ("det.onnx", &self.det_model),
            ("rec.onnx", &self.rec_model),
            ("dict.txt", &self.dict_file),
        ] {
            if !path.is_file() {
                missing.push(format!("{label} ({})", path.display()));
            }
        }
        if !missing.is_empty() {
            return Err(WaytransError::Ocr(format!(
                "ONNX OCR models not found: {}. Run `waytrans --setup-models --ocr-engine onnx`, place det.onnx/rec.onnx/dict.txt in {}, or set WAYTRANS_ONNX_MODEL_DIR.",
                missing.join(", "),
                self.det_model
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .display()
            )));
        }
        Ok(())
    }
}

pub(crate) fn download_file_atomic(url: &str, dest: &Path, min_bytes: u64) -> Result<()> {
    if dest.is_file() {
        if let Ok(meta) = fs::metadata(dest) {
            if meta.len() >= min_bytes {
                return Ok(());
            }
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            WaytransError::Ocr(format!("Failed creating directory {}: {e}", parent.display()))
        })?;
    }
    let resp = ureq::get(url).call().map_err(|e| {
        WaytransError::Ocr(format!("Failed downloading {url}: {e}"))
    })?;
    let mut bytes = Vec::new();
    resp.into_reader().read_to_end(&mut bytes).map_err(|e| {
        WaytransError::Ocr(format!("Failed reading download stream from {url}: {e}"))
    })?;
    if (bytes.len() as u64) < min_bytes {
        return Err(WaytransError::Ocr(format!(
            "Downloaded file from {url} is too small ({} bytes, expected >= {min_bytes})",
            bytes.len()
        )));
    }
    let tmp = dest.with_extension("tmp");
    fs::write(&tmp, &bytes).map_err(|e| {
        WaytransError::Ocr(format!("Failed writing {}: {e}", tmp.display()))
    })?;
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        WaytransError::Ocr(format!("Failed moving {} to {}: {e}", tmp.display(), dest.display()))
    })?;
    Ok(())
}

/// Download Japanese PP-OCR ONNX models (`det.onnx`, `rec.onnx`, `dict.txt`) into the model directory.
/// Existing files meeting the minimum size threshold are kept untouched (idempotent).
pub fn setup_onnx_models(model_dir: Option<&Path>) -> Result<OnnxModelPaths> {
    let dir = model_dir
        .map(PathBuf::from)
        .unwrap_or_else(OnnxModelPaths::default_dir);
    let paths = OnnxModelPaths::from_dir(&dir);

    let det_url = std::env::var("WAYTRANS_ONNX_DET_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DET_URL.to_string());
    let rec_url = std::env::var("WAYTRANS_ONNX_REC_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_REC_URL.to_string());
    let dict_url = std::env::var("WAYTRANS_ONNX_DICT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DICT_URL.to_string());

    println!("Setting up ONNX scene-text OCR models in {}...", dir.display());
    download_file_atomic(&det_url, &paths.det_model, 100_000)?;
    download_file_atomic(&rec_url, &paths.rec_model, 100_000)?;
    download_file_atomic(&dict_url, &paths.dict_file, 1_000)?;
    println!("ONNX OCR models ready.");
    Ok(paths)
}

/// Prepared NCHW tensor plus scaling factors back to original frame coordinates.
#[derive(Debug, Clone)]
pub struct DetTensor {
    pub data: Vec<f32>,
    pub width: u32,
    pub height: u32,
    pub scale_x: f32,
    pub scale_y: f32,
}

/// Prepared NCHW recognition tensor for a single cropped text line.
#[derive(Debug, Clone)]
pub struct RecTensor {
    pub data: Vec<f32>,
    pub width: u32,
    pub height: u32,
}

/// Erase masked regions (such as active overlay pills on self-capturing backends) from raw RGB bytes,
/// borrowing the original frame with zero copies when `mask_rects` is empty.
pub(crate) fn apply_rgb_masks_cow<'a>(frame: &'a Frame, mask_rects: &[Rect]) -> Cow<'a, Frame> {
    if mask_rects.is_empty() || frame.width == 0 || frame.height == 0 {
        return Cow::Borrowed(frame);
    }
    let mut rgb = frame.rgb.clone();
    let w = frame.width as i32;
    let h = frame.height as i32;
    for rect in mask_rects {
        let x0 = rect.left.clamp(0, w);
        let y0 = rect.top.clamp(0, h);
        let x1 = rect.right.clamp(0, w);
        let y1 = rect.bottom.clamp(0, h);
        for y in y0..y1 {
            let row_start = (y as usize * frame.width as usize + x0 as usize) * 3;
            let row_end = (y as usize * frame.width as usize + x1 as usize) * 3;
            if row_end <= rgb.len() {
                rgb[row_start..row_end].fill(0);
            }
        }
    }
    Cow::Owned(Frame::new(frame.width, frame.height, rgb))
}

/// Erase masked regions (such as active overlay pills on self-capturing backends) from raw RGB bytes.
pub fn apply_rgb_masks(frame: &Frame, mask_rects: &[Rect]) -> Frame {
    apply_rgb_masks_cow(frame, mask_rects).into_owned()
}

fn round_up_32(v: u32) -> u32 {
    v.max(32).div_ceil(32) * 32
}

/// Resize raw RGB frame to DBNet-compatible multiple-of-32 NCHW tensor with ImageNet normalization.
pub fn preprocess_det_frame(frame: &Frame, mask_rects: &[Rect]) -> DetTensor {
    let masked = apply_rgb_masks_cow(frame, mask_rects);
    let src_w = masked.width.max(1);
    let src_h = masked.height.max(1);
    let max_side = src_w.max(src_h);
    let ratio = if max_side > DET_MAX_SIDE {
        DET_MAX_SIDE as f32 / max_side as f32
    } else {
        1.0
    };
    let dst_w = round_up_32(((src_w as f32 * ratio).round() as u32).max(32));
    let dst_h = round_up_32(((src_h as f32 * ratio).round() as u32).max(32));
    let scale_x = dst_w as f32 / src_w as f32;
    let scale_y = dst_h as f32 / src_h as f32;

    let plane = (dst_w * dst_h) as usize;
    let mut data = vec![0.0f32; plane * 3];

    for dy in 0..dst_h {
        let sy = (((dy as f32 + 0.5) / scale_y - 0.5).round() as i32)
            .clamp(0, src_h as i32 - 1) as u32;
        for dx in 0..dst_w {
            let sx = (((dx as f32 + 0.5) / scale_x - 0.5).round() as i32)
                .clamp(0, src_w as i32 - 1) as u32;
            let src_idx = ((sy * src_w + sx) * 3) as usize;
            let dst_idx = (dy * dst_w + dx) as usize;
            if src_idx + 2 < masked.rgb.len() {
                for c in 0..3 {
                    let norm = masked.rgb[src_idx + c] as f32 / 255.0;
                    data[c * plane + dst_idx] = (norm - IMAGENET_MEAN[c]) / IMAGENET_STD[c];
                }
            }
        }
    }

    DetTensor {
        data,
        width: dst_w,
        height: dst_h,
        scale_x,
        scale_y,
    }
}

/// Extract axis-aligned text bounding boxes from a DBNet probability map in logical frame coordinates.
pub fn extract_boxes_from_prob_map(
    prob_map: &[f32],
    map_w: u32,
    map_h: u32,
    scale_x: f32,
    scale_y: f32,
    frame_w: u32,
    frame_h: u32,
    threshold: f32,
) -> Vec<Rect> {
    let w = map_w as usize;
    let h = map_h as usize;
    if w == 0 || h == 0 || prob_map.len() < w * h {
        return Vec::new();
    }

    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();
    let mut boxes = Vec::new();

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            if visited[idx] || prob_map[idx] < threshold {
                continue;
            }
            visited[idx] = true;
            queue.push_back((x, y));

            let (mut min_x, mut max_x) = (x, x);
            let (mut min_y, mut max_y) = (y, y);
            let mut count = 0usize;

            while let Some((cx, cy)) = queue.pop_front() {
                count += 1;
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                let neighbors = [
                    (cx.wrapping_sub(1), cy),
                    (cx + 1, cy),
                    (cx, cy.wrapping_sub(1)),
                    (cx, cy + 1),
                ];
                for (nx, ny) in neighbors {
                    if nx < w && ny < h {
                        let nidx = ny * w + nx;
                        if !visited[nidx] && prob_map[nidx] >= threshold {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            if count < 12 {
                continue;
            }

            let inv_sx = if scale_x > 0.0 { 1.0 / scale_x } else { 1.0 };
            let inv_sy = if scale_y > 0.0 { 1.0 / scale_y } else { 1.0 };
            let raw_top = (min_y as f32 * inv_sy).floor() as i32;
            let raw_bottom = ((max_y + 1) as f32 * inv_sy).ceil() as i32;
            let raw_h = (raw_bottom - raw_top).max(1);
            let pad_x = ((raw_h as f32 * 0.50).round() as i32)
                .clamp(4, ((raw_h as f32 * 0.70).round() as i32).max(32));
            let pad_y = ((raw_h as f32 * 0.60).round() as i32).clamp(4, 28);
            let left = ((min_x as f32 * inv_sx).floor() as i32 - pad_x).clamp(0, frame_w as i32 - 1);
            let top = (raw_top - pad_y).clamp(0, frame_h as i32 - 1);
            let right =
                (((max_x + 1) as f32 * inv_sx).ceil() as i32 + pad_x).clamp(left + 1, frame_w as i32);
            let bottom = (raw_bottom + pad_y).clamp(top + 1, frame_h as i32);

            if right - left >= 8 && bottom - top >= 6 {
                boxes.push(Rect {
                    left,
                    top,
                    right,
                    bottom,
                });
            }
        }
    }

    boxes.sort_by_key(|r| (r.top, r.left));
    boxes
}

/// Crop a detected line region from the raw RGB frame and normalize to `[-1.0, 1.0]` NCHW for recognition.
pub fn preprocess_rec_crop(frame: &Frame, rect: Rect) -> RecTensor {
    let x0 = rect.left.clamp(0, frame.width as i32 - 1) as u32;
    let y0 = rect.top.clamp(0, frame.height as i32 - 1) as u32;
    let x1 = rect.right.clamp(x0 as i32 + 1, frame.width as i32) as u32;
    let y1 = rect.bottom.clamp(y0 as i32 + 1, frame.height as i32) as u32;
    let cw = (x1 - x0).max(1);
    let ch = (y1 - y0).max(1);

    let dst_h = REC_TARGET_HEIGHT;
    let dst_w = (((cw as f32 / ch as f32) * dst_h as f32).ceil() as u32).clamp(16, REC_MAX_WIDTH);
    let plane = (dst_w * dst_h) as usize;
    let mut data = vec![0.0f32; plane * 3];

    for dy in 0..dst_h {
        let sy = y0 + (((dy as f32 + 0.5) * ch as f32 / dst_h as f32) as u32).min(ch - 1);
        for dx in 0..dst_w {
            let sx = x0 + (((dx as f32 + 0.5) * cw as f32 / dst_w as f32) as u32).min(cw - 1);
            let src_idx = ((sy * frame.width + sx) * 3) as usize;
            let dst_idx = (dy * dst_w + dx) as usize;
            if src_idx + 2 < frame.rgb.len() {
                for c in 0..3 {
                    let norm = frame.rgb[src_idx + c] as f32 / 255.0;
                    data[c * plane + dst_idx] = (norm - 0.5) / 0.5;
                }
            }
        }
    }

    RecTensor {
        data,
        width: dst_w,
        height: dst_h,
    }
}

/// Greedy CTC decoder collapsing repeated indices and blank index `0` into text and mean confidence (`0..=100`).
pub fn ctc_decode(logits: &[f32], steps: usize, classes: usize, dict: &[String]) -> (String, f32) {
    if steps == 0 || classes == 0 || logits.len() < steps * classes {
        return (String::new(), 0.0);
    }

    let mut out = String::new();
    let mut conf_sum = 0.0f32;
    let mut conf_count = 0usize;
    let mut prev_idx: Option<usize> = None;

    for t in 0..steps {
        let row = &logits[t * classes..(t + 1) * classes];
        let mut best_idx = 0usize;
        let mut best_val = f32::NEG_INFINITY;
        for (i, &v) in row.iter().enumerate() {
            if v > best_val {
                best_val = v;
                best_idx = i;
            }
        }

        if best_idx != 0 && prev_idx != Some(best_idx) {
            if let Some(ch) = dict.get(best_idx - 1) {
                let mut row_min = f32::INFINITY;
                let mut row_sum = 0.0f32;
                for &v in row {
                    if v < row_min {
                        row_min = v;
                    }
                    row_sum += v;
                }
                let already_probs = row_min >= -1e-4
                    && best_val <= 1.0 + 1e-4
                    && (0.98..=1.02).contains(&row_sum);
                let prob = if already_probs {
                    best_val.clamp(0.0, 1.0)
                } else {
                    let mut denom = 0.0f32;
                    for &v in row {
                        denom += (v - best_val).exp();
                    }
                    if denom > 0.0 { 1.0 / denom } else { 0.0 }
                };
                out.push_str(ch);
                conf_sum += prob * 100.0;
                conf_count += 1;
            }
        }
        prev_idx = Some(best_idx);
    }

    let mean_conf = if conf_count > 0 {
        conf_sum / conf_count as f32
    } else {
        0.0
    };
    (out.trim().to_string(), mean_conf)
}

pub fn load_dictionary(path: &Path) -> Result<Vec<String>> {
    let raw = fs::read_to_string(path).map_err(|e| {
        WaytransError::Ocr(format!("Failed reading ONNX dictionary {}: {e}", path.display()))
    })?;
    Ok(raw
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

pub(crate) fn parse_det_prob_map_shape(shape: &[i64]) -> Result<(u32, u32)> {
    let (h, w) = match shape {
        [1, 1, h, w] => (*h, *w),
        [1, h, w] => (*h, *w),
        [h, w] => (*h, *w),
        _ => {
            return Err(WaytransError::Ocr(format!(
                "Unsupported ONNX detector output shape {shape:?}; expected [1,1,H,W], [1,H,W], or [H,W]"
            )));
        }
    };
    if h <= 0 || w <= 0 {
        return Err(WaytransError::Ocr(format!(
            "Invalid ONNX detector output dimensions {shape:?}"
        )));
    }
    Ok((w as u32, h as u32))
}

pub(crate) fn parse_rec_logits_shape(shape: &[i64]) -> Result<(usize, usize)> {
    let (steps, classes) = match shape {
        [1, t, c] => (*t, *c),
        [t, c] => (*t, *c),
        _ => {
            return Err(WaytransError::Ocr(format!(
                "Unsupported ONNX recognizer output shape {shape:?}; expected [1,T,C] or [T,C]"
            )));
        }
    };
    if steps <= 0 || classes <= 0 {
        return Err(WaytransError::Ocr(format!(
            "Invalid ONNX recognizer output dimensions {shape:?}"
        )));
    }
    Ok((steps as usize, classes as usize))
}

fn run_rec_single(
    rec: &mut Session,
    rec_input_name: &str,
    rec_output_name: &str,
    dict: &[String],
    crop: RecTensor,
    orig_rect: Rect,
    min_line_confidence: f32,
) -> Result<Option<OcrLine>> {
    let rec_input = Tensor::from_array((
        [1usize, 3, crop.height as usize, crop.width as usize],
        crop.data,
    ))
    .map_err(|e| WaytransError::Ocr(format!("Failed building rec input tensor: {e}")))?;

    let rec_outputs = rec
        .run(ort::inputs![rec_input_name => rec_input])
        .map_err(|e| WaytransError::Ocr(format!("ONNX recognizer inference failed: {e}")))?;

    let rec_val = rec_outputs.get(rec_output_name).ok_or_else(|| {
        WaytransError::Ocr(format!(
            "Missing recognizer output tensor '{rec_output_name}'"
        ))
    })?;
    let (rec_shape, rec_data) = rec_val
        .try_extract_tensor::<f32>()
        .map_err(|e| WaytransError::Ocr(format!("Failed extracting recognizer output: {e}")))?;
    let (steps, classes) = parse_rec_logits_shape(rec_shape)?;
    let (text, conf) = ctc_decode(rec_data, steps, classes, dict);
    if !text.is_empty() && conf >= min_line_confidence {
        Ok(Some(OcrLine {
            text,
            left: orig_rect.left,
            top: orig_rect.top,
            width: orig_rect.width(),
            height: orig_rect.height(),
            conf,
        }))
    } else {
        Ok(None)
    }
}

/// Detect and trim a standalone leading `>` narration chevron cursor from a recognition crop
/// without altering the reported `OcrLine` bounding box (so `InkPatch` still masks the cursor).
///
/// Uses polarity-aware ink projection and strict right-pointing chevron geometry (vertical mirror
/// symmetry, hollow center-left, empty top/bottom-right corners, solid middle-right apex) so real
/// Japanese characters like `フ`, `く`, `日`, or `コ` are never trimmed.
pub(crate) fn trim_leading_cursor_for_rec(frame: &Frame, rect: Rect) -> Rect {
    let x0 = rect.left.clamp(0, frame.width as i32 - 1) as usize;
    let y0 = rect.top.clamp(0, frame.height as i32 - 1) as usize;
    let x1 = rect.right.clamp(x0 as i32 + 1, frame.width as i32) as usize;
    let y1 = rect.bottom.clamp(y0 as i32 + 1, frame.height as i32) as usize;
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw < ch * 2 || ch < 14 || frame.rgb.len() < (frame.width * frame.height * 3) as usize {
        return rect;
    }

    let fw = frame.width as usize;
    let luma_at = |x: usize, y: usize| -> i32 {
        let i = (y * fw + x) * 3;
        (frame.rgb[i] as i32 * 77 + frame.rgb[i + 1] as i32 * 150 + frame.rgb[i + 2] as i32 * 29)
            >> 8
    };

    // Estimate local background luma from top & bottom border rows of the crop.
    let mut bg_sum = 0i64;
    let mut bg_cnt = 0i64;
    for x in x0..x1 {
        bg_sum += luma_at(x, y0) as i64;
        bg_sum += luma_at(x, y1 - 1) as i64;
        bg_cnt += 2;
    }
    let bg_luma = (bg_sum / bg_cnt.max(1)) as i32;

    // Inspect only the leading prefix where a cursor + gap + next glyph start can live.
    let scan_w = cw.min((ch * 3).max(48));
    let mut col_counts = vec![0usize; scan_w];
    let mut ink = vec![false; scan_w * ch];
    let contrast_thresh = 45;

    for dy in 0..ch {
        for dx in 0..scan_w {
            let diff = (luma_at(x0 + dx, y0 + dy) - bg_luma).abs();
            if diff >= contrast_thresh {
                ink[dy * scan_w + dx] = true;
                col_counts[dx] += 1;
            }
        }
    }

    let col_min_px = (ch / 18).max(2);
    let Some(g_start) = col_counts.iter().position(|&c| c >= col_min_px) else {
        return rect;
    };
    let mut g_end = g_start;
    while g_end < scan_w && col_counts[g_end] >= col_min_px {
        g_end += 1;
    }
    let g_w = g_end - g_start;
    if g_w < (ch / 4).max(6) || g_w > (ch * 95) / 100 {
        return rect;
    }

    // Must be followed by a clear vertical gap (>= 4 px) and then actual text ink.
    let Some(next_rel) = col_counts[g_end..].iter().position(|&c| c >= col_min_px) else {
        return rect;
    };
    if next_rel < 4 {
        return rect;
    }
    let next_start = g_end + next_rel;

    // Compute vertical ink bounds of the candidate leading glyph.
    let mut ink_top = ch;
    let mut ink_bottom = 0usize;
    for dy in 0..ch {
        for dx in g_start..g_end {
            if ink[dy * scan_w + dx] {
                ink_top = ink_top.min(dy);
                ink_bottom = ink_bottom.max(dy);
            }
        }
    }
    if ink_bottom <= ink_top {
        return rect;
    }
    let ink_h = ink_bottom - ink_top + 1;
    if ink_h < (ch * 30) / 100 {
        return rect;
    }

    // 1. Vertical mirror symmetry around the glyph's own midpoint.
    let mut sym_inter = 0usize;
    let mut sym_union = 0usize;
    for dy in 0..ink_h {
        let y_a = ink_top + dy;
        let y_b = ink_bottom - dy;
        for dx in g_start..g_end {
            let a = ink[y_a * scan_w + dx];
            let b = ink[y_b * scan_w + dx];
            if a && b {
                sym_inter += 1;
            }
            if a || b {
                sym_union += 1;
            }
        }
    }
    if sym_union == 0 || (sym_inter as f32 / sym_union as f32) < 0.65 {
        return rect;
    }

    // Helper: fraction of ink pixels in a normalized sub-box [rx0..rx1] x [ry0..ry1] of the glyph.
    let region_density = |rx0: f32, rx1: f32, ry0: f32, ry1: f32| -> f32 {
        let sx0 = g_start + ((g_w as f32 * rx0).floor() as usize).min(g_w - 1);
        let sx1 = g_start + ((g_w as f32 * rx1).ceil() as usize).clamp(1, g_w);
        let sy0 = ink_top + ((ink_h as f32 * ry0).floor() as usize).min(ink_h - 1);
        let sy1 = ink_top + ((ink_h as f32 * ry1).ceil() as usize).clamp(1, ink_h);
        if sx1 <= sx0 || sy1 <= sy0 {
            return 0.0;
        }
        let mut hits = 0usize;
        let mut total = 0usize;
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                total += 1;
                if ink[y * scan_w + x] {
                    hits += 1;
                }
            }
        }
        hits as f32 / total.max(1) as f32
    };

    // 2. Strict `>` chevron shape:
    //    - top-right & bottom-right corners empty
    //    - center-left hollow
    //    - middle-right apex solid
    //    - top-left & bottom-left arms solid
    let top_right = region_density(0.60, 1.0, 0.0, 0.25);
    let bot_right = region_density(0.60, 1.0, 0.75, 1.0);
    let center_left = region_density(0.0, 0.35, 0.35, 0.65);
    let mid_right = region_density(0.70, 1.0, 0.32, 0.68);
    let top_left = region_density(0.0, 0.45, 0.0, 0.30);
    let bot_left = region_density(0.0, 0.45, 0.70, 1.0);

    if top_right < 0.15
        && bot_right < 0.15
        && center_left < 0.15
        && mid_right >= 0.20
        && top_left >= 0.15
        && bot_left >= 0.15
    {
        let trim_left = (x0 + next_start.saturating_sub(4)) as i32;
        if trim_left > rect.left && trim_left + 8 < rect.right {
            return Rect {
                left: trim_left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
        }
    }

    rect
}

/// Run CRNN recognition across detected text boxes sequentially at each box's native width
/// (avoids padding short speaker/choice crops up to the widest dialogue line on CPU).
pub(crate) fn run_rec_batch(
    rec: &mut Session,
    rec_input_name: &str,
    rec_output_name: &str,
    dict: &[String],
    frame: &Frame,
    boxes: &[(Rect, Rect)],
    min_line_confidence: f32,
) -> Result<Vec<OcrLine>> {
    if boxes.is_empty() {
        return Ok(Vec::new());
    }
    let mut lines = Vec::with_capacity(boxes.len());
    for &(orig_rect, crop_rect) in boxes {
        let trimmed_crop = trim_leading_cursor_for_rec(frame, crop_rect);
        let crop = preprocess_rec_crop(frame, trimmed_crop);
        if let Some(line) = run_rec_single(
            rec,
            rec_input_name,
            rec_output_name,
            dict,
            crop,
            orig_rect,
            min_line_confidence,
        )? {
            lines.push(line);
        }
    }
    Ok(lines)
}

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "C" fn(version: u32) -> *const c_void,
    get_version_string: unsafe extern "C" fn() -> *const c_char,
}

pub(crate) struct OrtRuntimeInfo {
    pub(crate) dylib_path: String,
    pub(crate) version: String,
    pub(crate) env: Environment,
}

static ORT_INIT: OnceLock<OrtRuntimeInfo> = OnceLock::new();

fn candidate_ort_libraries() -> Vec<String> {
    let mut out = Vec::new();
    for env_key in ["WAYTRANS_ORT_DYLIB_PATH", "ORT_DYLIB_PATH"] {
        if let Ok(val) = std::env::var(env_key) {
            if !val.trim().is_empty() {
                out.push(val);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        out.push("onnxruntime.dll".to_string());
    }
    #[cfg(not(target_os = "windows"))]
    {
        out.push("libonnxruntime.so.1".to_string());
        out.push("libonnxruntime.so".to_string());
        out.push("/usr/lib/libonnxruntime.so.1".to_string());
        out.push("/usr/lib/libonnxruntime.so".to_string());
        out.push("/usr/local/lib/libonnxruntime.so".to_string());
    }
    out
}

pub(crate) fn ensure_ort_runtime() -> Result<&'static OrtRuntimeInfo> {
    if let Some(info) = ORT_INIT.get() {
        return Ok(info);
    }

    let mut last_err = String::new();
    for candidate in candidate_ort_libraries() {
        let version = match unsafe { Library::new(&candidate) } {
            Ok(lib) => unsafe {
                let get_base = match lib
                    .get::<unsafe extern "C" fn() -> *const OrtApiBase>(b"OrtGetApiBase\0")
                {
                    Ok(f) => f,
                    Err(e) => {
                        last_err = format!("{candidate}: missing OrtGetApiBase ({e})");
                        continue;
                    }
                };
                let base_ptr = get_base();
                if base_ptr.is_null() {
                    last_err = format!("{candidate}: OrtGetApiBase returned null");
                    continue;
                }
                let ver_ptr = ((*base_ptr).get_version_string)();
                if ver_ptr.is_null() {
                    "unknown".to_string()
                } else {
                    CStr::from_ptr(ver_ptr).to_string_lossy().into_owned()
                }
            },
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };

        let env = ort::init_from(&candidate)
            .map_err(|e| {
                WaytransError::Ocr(format!(
                    "Failed initializing ONNX Runtime from {candidate}: {e}"
                ))
            })?
            .with_name("waytrans-ocr")
            .build()
            .map_err(|e| {
                WaytransError::Ocr(format!(
                    "Failed building ONNX Runtime environment from {candidate}: {e}"
                ))
            })?;

        return Ok(ORT_INIT.get_or_init(|| OrtRuntimeInfo {
            dylib_path: candidate,
            version,
            env,
        }));
    }

    Err(WaytransError::Ocr(format!(
        "ONNX Runtime shared library not found ({last_err}). Install onnxruntime (libonnxruntime.so / onnxruntime.dll) or set ORT_DYLIB_PATH to use `--ocr-engine onnx`."
    )))
}

struct OnnxSessions {
    det: Session,
    det_input_name: String,
    det_output_name: String,
    rec: Session,
    rec_input_name: String,
    rec_output_name: String,
    dict: Vec<String>,
}

pub(crate) fn load_onnx_session(
    env: &Environment,
    model_path: &Path,
    intra_threads: usize,
) -> Result<(Session, String, String)> {
    let session = Session::builder(env)
        .map_err(|e| WaytransError::Ocr(format!("Failed creating ORT session builder: {e}")))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| WaytransError::Ocr(format!("Failed setting ORT optimization level: {e}")))?
        .with_intra_threads(intra_threads)
        .map_err(|e| WaytransError::Ocr(format!("Failed setting ORT intra threads: {e}")))?
        .commit_from_file(model_path)
        .map_err(|e| {
            WaytransError::Ocr(format!("Failed loading ONNX model {}: {e}", model_path.display()))
        })?;

    let input_name = session
        .inputs()
        .first()
        .map(|i| i.name().to_string())
        .ok_or_else(|| {
            WaytransError::Ocr(format!("ONNX model {} has no inputs", model_path.display()))
        })?;
    let output_name = session
        .outputs()
        .first()
        .map(|o| o.name().to_string())
        .ok_or_else(|| {
            WaytransError::Ocr(format!("ONNX model {} has no outputs", model_path.display()))
        })?;
    Ok((session, input_name, output_name))
}

/// ONNX Runtime scene-text OCR backend operating directly on raw RGB frames.
pub struct OnnxOcr {
    paths: OnnxModelPaths,
    sessions: Mutex<Option<OnnxSessions>>,
}

impl OnnxOcr {
    pub fn new(model_dir: Option<PathBuf>) -> Self {
        let dir = model_dir.unwrap_or_else(OnnxModelPaths::default_dir);
        Self {
            paths: OnnxModelPaths::from_dir(&dir),
            sessions: Mutex::new(None),
        }
    }

    pub fn model_paths(&self) -> &OnnxModelPaths {
        &self.paths
    }

    pub fn check_available(&self) -> Result<String> {
        let rt = ensure_ort_runtime()?;
        self.paths.validate()?;
        Ok(format!("{} ({})", rt.version, rt.dylib_path))
    }

    fn ensure_sessions(&self) -> Result<()> {
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| WaytransError::Ocr("ONNX session mutex poisoned".into()))?;
        if guard.is_some() {
            return Ok(());
        }
        let rt = ensure_ort_runtime()?;
        self.paths.validate()?;
        let dict = load_dictionary(&self.paths.dict_file)?;
        let intra_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(2);
        let (det, det_input_name, det_output_name) =
            load_onnx_session(&rt.env, &self.paths.det_model, intra_threads)?;
        let (rec, rec_input_name, rec_output_name) =
            load_onnx_session(&rt.env, &self.paths.rec_model, intra_threads)?;
        *guard = Some(OnnxSessions {
            det,
            det_input_name,
            det_output_name,
            rec,
            rec_input_name,
            rec_output_name,
            dict,
        });
        Ok(())
    }
}

impl OcrEngine for OnnxOcr {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        _lang: &str,
        _psm: i32,
        _min_confidence: f32,
        min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        if frame.width == 0 || frame.height == 0 {
            return Ok(Vec::new());
        }
        self.ensure_sessions()?;
        let masked_frame = apply_rgb_masks_cow(frame, mask_rects);
        let det_tensor = preprocess_det_frame(&masked_frame, &[]);

        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| WaytransError::Ocr("ONNX session mutex poisoned".into()))?;
        let sessions = guard
            .as_mut()
            .ok_or_else(|| WaytransError::Ocr("ONNX sessions failed to initialize".into()))?;

        let det_input = Tensor::from_array((
            [1usize, 3, det_tensor.height as usize, det_tensor.width as usize],
            det_tensor.data,
        ))
        .map_err(|e| WaytransError::Ocr(format!("Failed building det input tensor: {e}")))?;

        let det_outputs = sessions
            .det
            .run(ort::inputs![sessions.det_input_name.as_str() => det_input])
            .map_err(|e| WaytransError::Ocr(format!("ONNX detector inference failed: {e}")))?;

        let det_val = det_outputs
            .get(sessions.det_output_name.as_str())
            .ok_or_else(|| {
                WaytransError::Ocr(format!(
                    "Missing detector output tensor '{}'",
                    sessions.det_output_name
                ))
            })?;
        let (det_shape, det_data) = det_val
            .try_extract_tensor::<f32>()
            .map_err(|e| WaytransError::Ocr(format!("Failed extracting detector output: {e}")))?;
        let (map_w, map_h) = parse_det_prob_map_shape(det_shape)?;
        let scale_x = map_w as f32 / frame.width.max(1) as f32;
        let scale_y = map_h as f32 / frame.height.max(1) as f32;
        let boxes = extract_boxes_from_prob_map(
            det_data,
            map_w,
            map_h,
            scale_x,
            scale_y,
            frame.width,
            frame.height,
            DET_PROB_THRESHOLD,
        );
        drop(det_outputs);

        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let box_pairs: Vec<(Rect, Rect)> = boxes.into_iter().map(|r| (r, r)).collect();
        run_rec_batch(
            &mut sessions.rec,
            &sessions.rec_input_name,
            &sessions.rec_output_name,
            &sessions.dict,
            &masked_frame,
            &box_pairs,
            min_line_confidence,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_raw_rgb_region_and_pads_det_tensor_to_multiple_of_32() {
        let frame = Frame::new(100, 50, vec![200u8; 100 * 50 * 3]);
        let masked = apply_rgb_masks(&frame, &[Rect::from_xywh(10, 10, 20, 10)]);
        let inside_idx = ((15 * 100 + 15) * 3) as usize;
        let outside_idx = ((2 * 100 + 2) * 3) as usize;
        assert_eq!(&masked.rgb[inside_idx..inside_idx + 3], &[0, 0, 0]);
        assert_eq!(&masked.rgb[outside_idx..outside_idx + 3], &[200, 200, 200]);

        let det = preprocess_det_frame(&frame, &[Rect::from_xywh(10, 10, 20, 10)]);
        assert_eq!(det.width % 32, 0);
        assert_eq!(det.height % 32, 0);
        assert_eq!(det.data.len(), (det.width * det.height * 3) as usize);
    }

    #[test]
    fn extracts_boxes_from_prob_map_and_returns_zero_on_empty_scene() {
        let empty = vec![0.05f32; 64 * 32];
        let none = extract_boxes_from_prob_map(&empty, 64, 32, 1.0, 1.0, 64, 32, 0.3);
        assert!(none.is_empty());

        let mut map = vec![0.0f32; 128 * 64];
        for y in 16..28 {
            for x in 20..80 {
                map[y * 128 + x] = 0.9;
            }
        }
        let boxes = extract_boxes_from_prob_map(&map, 128, 64, 1.0, 1.0, 128, 64, 0.3);
        assert_eq!(boxes.len(), 1);
        assert!(boxes[0].left <= 20 && boxes[0].right >= 80);
        assert!(boxes[0].top <= 16 && boxes[0].bottom >= 28);
    }

    #[test]
    fn decodes_japanese_ctc_logits_collapsing_blanks_and_repeats() {
        let dict = vec!["明".to_string(), "日".to_string(), "は".to_string()];
        // 4 classes: [blank=0, 明=1, 日=2, は=3], 6 timesteps: [1, 1, 0, 2, 3, 0] -> "明日は"
        let seq = [1usize, 1, 0, 2, 3, 0];
        let mut logits = vec![-5.0f32; seq.len() * 4];
        for (t, &cls) in seq.iter().enumerate() {
            logits[t * 4 + cls] = 5.0;
        }
        let (text, conf) = ctc_decode(&logits, seq.len(), 4, &dict);
        assert_eq!(text, "明日は");
        assert!(conf > 95.0, "expected high confidence, got {conf}");
    }

    #[test]
    fn reports_clear_actionable_error_when_onnx_runtime_or_models_missing() {
        let missing_dir = std::env::temp_dir().join("waytrans_nonexistent_onnx_dir_15");
        let ocr = OnnxOcr::new(Some(missing_dir));
        let err = ocr.model_paths().validate().unwrap_err().to_string();
        assert!(err.contains("det.onnx"));
        assert!(err.contains("WAYTRANS_ONNX_MODEL_DIR"));
        assert!(err.contains("--setup-models --ocr-engine onnx"));
    }

    #[test]
    fn parses_det_and_rec_output_tensor_shapes() {
        assert_eq!(parse_det_prob_map_shape(&[1, 1, 320, 640]).unwrap(), (640, 320));
        assert_eq!(parse_det_prob_map_shape(&[1, 320, 640]).unwrap(), (640, 320));
        assert_eq!(parse_det_prob_map_shape(&[320, 640]).unwrap(), (640, 320));
        assert!(parse_det_prob_map_shape(&[1, 3, 320, 640]).is_err());

        assert_eq!(parse_rec_logits_shape(&[1, 40, 4400]).unwrap(), (40, 4400));
        assert_eq!(parse_rec_logits_shape(&[40, 4400]).unwrap(), (40, 4400));
        assert!(parse_rec_logits_shape(&[1, 1, 40, 4400]).is_err());
    }

    #[test]
    fn setup_onnx_models_is_idempotent_when_files_exist() {
        let dir = std::env::temp_dir().join(format!("waytrans-onnx-setup-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("det.onnx"), vec![0u8; 120_000]).unwrap();
        fs::write(dir.join("rec.onnx"), vec![0u8; 120_000]).unwrap();
        fs::write(dir.join("dict.txt"), "あ\n".repeat(1_000)).unwrap();

        let paths = setup_onnx_models(Some(&dir)).unwrap();
        assert_eq!(paths, OnnxModelPaths::from_dir(&dir));
        assert!(paths.validate().is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trims_leading_chevron_cursor_but_preserves_katakana_fu_shape() {
        let (w, h) = (300u32, 60u32);
        let mut chevron_frame = Frame::new(w, h, vec![20u8; (w * h * 3) as usize]);
        let set_px = |f: &mut Frame, x: u32, y: u32| {
            let idx = ((y * f.width + x) * 3) as usize;
            f.rgb[idx..idx + 3].copy_from_slice(&[240, 240, 240]);
        };
        for dy in 0..=18u32 {
            let x = 10 + (dy * 23) / 18;
            for dx in 0..4u32 {
                set_px(&mut chevron_frame, x + dx, 12 + dy);
                set_px(&mut chevron_frame, x + dx, 48 - dy);
            }
        }
        for y in 12..48u32 {
            for x in 50..240u32 {
                set_px(&mut chevron_frame, x, y);
            }
        }
        let rect = Rect::from_xywh(4, 4, 260, 52);
        let trimmed = trim_leading_cursor_for_rec(&chevron_frame, rect);
        assert!(
            trimmed.left >= 44 && trimmed.left <= 50,
            "expected leading `>` chevron trimmed before x=50, got {:?}",
            trimmed
        );

        let mut fu_frame = Frame::new(w, h, vec![20u8; (w * h * 3) as usize]);
        for y in 12..17u32 {
            for x in 10..34u32 {
                set_px(&mut fu_frame, x, y);
            }
        }
        for dy in 0..32u32 {
            let x = 33 - (dy * 22) / 32;
            for dx in 0..4u32 {
                set_px(&mut fu_frame, x + dx, 16 + dy);
            }
        }
        for y in 12..48u32 {
            for x in 50..240u32 {
                set_px(&mut fu_frame, x, y);
            }
        }
        let preserved = trim_leading_cursor_for_rec(&fu_frame, rect);
        assert_eq!(
            preserved, rect,
            "real asymmetric `フ`-like glyph must NOT be trimmed"
        );
    }
}
