use std::borrow::Cow;
use std::ffi::{c_char, c_void, CStr};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use libloading::Library;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use waytrans_core::{Frame, OcrLine, Rect, Result, WaytransError};

use crate::model_io::{download_file_atomic, DownloadConfig};

pub const DEFAULT_REC_URL: &str =
    "https://huggingface.co/breezedeus/cnocr-ppocr-japan_PP-OCRv3/resolve/main/japan_PP-OCRv3_rec_infer.onnx";
pub const DEFAULT_DICT_URL: &str =
    "https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/main/ppocr/utils/dict/japan_dict.txt";

pub const REC_TARGET_HEIGHT: u32 = 48;
pub const REC_MAX_WIDTH: u32 = 640;

#[derive(Debug, Clone, Copy)]
pub struct ModelSpec {
    pub label: &'static str,
    pub subdir: &'static str,
    pub dir_env: &'static str,
    pub det_url_env: &'static str,
    pub rec_url_env: &'static str,
    pub dict_url_env: &'static str,
    pub default_det_url: &'static str,
    pub default_rec_url: &'static str,
    pub default_dict_url: &'static str,
    pub cli_engine_flag: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPaths {
    pub det_model: PathBuf,
    pub rec_model: PathBuf,
    pub dict_file: PathBuf,
}

impl ModelPaths {
    pub fn from_dir(dir: &Path) -> Self {
        Self {
            det_model: dir.join("det.onnx"),
            rec_model: dir.join("rec.onnx"),
            dict_file: dir.join("dict.txt"),
        }
    }

    pub fn default_dir(spec: &ModelSpec) -> PathBuf {
        if let Ok(p) = std::env::var(spec.dir_env) {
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
            .join(spec.subdir)
    }

    pub fn validate(&self, spec: &ModelSpec) -> Result<()> {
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
                "{} models not found: {}. Run `waytrans --setup-models --ocr-engine {}`, place det.onnx/rec.onnx/dict.txt in {}, or set {}.",
                spec.label,
                missing.join(", "),
                spec.cli_engine_flag,
                self.det_model
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .display(),
                spec.dir_env
            )));
        }
        Ok(())
    }
}

fn env_url_or_default(key: &str, default_url: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_url.to_string())
}

pub fn setup_models(spec: &ModelSpec, model_dir: Option<&Path>) -> Result<ModelPaths> {
    let dir = model_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| ModelPaths::default_dir(spec));
    let paths = ModelPaths::from_dir(&dir);
    let config = DownloadConfig::setup();

    let det_url = env_url_or_default(spec.det_url_env, spec.default_det_url);
    let rec_url = env_url_or_default(spec.rec_url_env, spec.default_rec_url);
    let dict_url = env_url_or_default(spec.dict_url_env, spec.default_dict_url);

    println!("Setting up {} models in {}...", spec.label, dir.display());
    download_file_atomic(&det_url, &paths.det_model, 100_000, &config)?;
    download_file_atomic(&rec_url, &paths.rec_model, 100_000, &config)?;
    download_file_atomic(&dict_url, &paths.dict_file, 1_000, &config)?;
    println!("{} models ready.", spec.label);
    Ok(paths)
}

#[derive(Debug, Clone)]
pub struct RecTensor {
    pub data: Vec<f32>,
    pub width: u32,
    pub height: u32,
}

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

pub fn apply_rgb_masks(frame: &Frame, mask_rects: &[Rect]) -> Frame {
    apply_rgb_masks_cow(frame, mask_rects).into_owned()
}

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
                    if denom > 0.0 {
                        1.0 / denom
                    } else {
                        0.0
                    }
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
        WaytransError::Ocr(format!(
            "Failed reading ONNX dictionary {}: {e}",
            path.display()
        ))
    })?;
    Ok(raw
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .filter(|l| !l.is_empty())
        .collect())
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

    let mut bg_sum = 0i64;
    let mut bg_cnt = 0i64;
    for x in x0..x1 {
        bg_sum += luma_at(x, y0) as i64;
        bg_sum += luma_at(x, y1 - 1) as i64;
        bg_cnt += 2;
    }
    let bg_luma = (bg_sum / bg_cnt.max(1)) as i32;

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

    let Some(next_rel) = col_counts[g_end..].iter().position(|&c| c >= col_min_px) else {
        return rect;
    };
    if next_rel < 4 {
        return rect;
    }
    let next_start = g_end + next_rel;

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

fn candidate_ort_libraries() -> Vec<(bool, String)> {
    let mut out = Vec::new();
    for env_key in ["WAYTRANS_ORT_DYLIB_PATH", "ORT_DYLIB_PATH"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push((true, trimmed.to_string()));
            }
        }
    }
    for path in [
        "libonnxruntime.so.1",
        "libonnxruntime.so",
        "/usr/lib/libonnxruntime.so.1",
        "/usr/lib/libonnxruntime.so",
        "/usr/local/lib/libonnxruntime.so",
    ] {
        out.push((false, path.to_string()));
    }
    out
}

fn format_missing_ort_runtime_error(detail: &str) -> String {
    format!(
        "ONNX Runtime shared library not found ({detail}). Install `onnxruntime-cpu` (Arch/CachyOS: `sudo pacman -S onnxruntime-cpu`) or onnxruntime (libonnxruntime.so / onnxruntime.dll), or set ORT_DYLIB_PATH to use neural OCR (`--ocr-engine meiki` or `--ocr-engine onnx`)."
    )
}

fn probe_ort_candidates(candidates: &[(bool, String)]) -> Result<(String, String)> {
    let mut explicit_err: Option<String> = None;
    let mut last_err = String::new();
    for (is_explicit, candidate) in candidates {
        let probe = match unsafe { Library::new(candidate) } {
            Ok(lib) => unsafe {
                match lib
                    .get::<unsafe extern "C" fn() -> *const OrtApiBase>(b"OrtGetApiBase\0")
                {
                    Ok(get_base) => {
                        let base_ptr = get_base();
                        if base_ptr.is_null() {
                            Err(format!("{candidate}: OrtGetApiBase returned null"))
                        } else {
                            let ver_ptr = ((*base_ptr).get_version_string)();
                            let version = if ver_ptr.is_null() {
                                "unknown".to_string()
                            } else {
                                CStr::from_ptr(ver_ptr).to_string_lossy().into_owned()
                            };
                            Ok(version)
                        }
                    }
                    Err(e) => Err(format!("{candidate}: missing OrtGetApiBase ({e})")),
                }
            },
            Err(e) => Err(format!("{candidate}: {e}")),
        };
        match probe {
            Ok(version) => return Ok((candidate.clone(), version)),
            Err(err) => {
                if *is_explicit && explicit_err.is_none() {
                    explicit_err = Some(err.clone());
                }
                last_err = err;
            }
        }
    }

    let detail = explicit_err.unwrap_or(last_err);
    Err(WaytransError::Ocr(format_missing_ort_runtime_error(&detail)))
}

pub(crate) fn ensure_ort_runtime() -> Result<&'static OrtRuntimeInfo> {
    if let Some(info) = ORT_INIT.get() {
        return Ok(info);
    }

    let candidates = candidate_ort_libraries();
    let (candidate, version) = probe_ort_candidates(&candidates)?;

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

    Ok(ORT_INIT.get_or_init(|| OrtRuntimeInfo {
        dylib_path: candidate,
        version,
        env,
    }))
}

pub(crate) fn default_intra_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
}

pub(crate) fn check_ort_available(paths: &ModelPaths, spec: &ModelSpec) -> Result<String> {
    let rt = ensure_ort_runtime()?;
    paths.validate(spec)?;
    Ok(format!("{} ({})", rt.version, rt.dylib_path))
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
            WaytransError::Ocr(format!(
                "Failed loading ONNX model {}: {e}",
                model_path.display()
            ))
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
            WaytransError::Ocr(format!(
                "ONNX model {} has no outputs",
                model_path.display()
            ))
        })?;
    Ok((session, input_name, output_name))
}

pub(crate) struct LazyOrtSessions<S> {
    inner: Mutex<Option<S>>,
}

impl<S> LazyOrtSessions<S> {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub(crate) fn with_initialized<R>(
        &self,
        paths: &ModelPaths,
        spec: &ModelSpec,
        init: impl FnOnce(&OrtRuntimeInfo, &ModelPaths, usize) -> Result<S>,
        op: impl FnOnce(&mut S) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| WaytransError::Ocr(format!("{} session mutex poisoned", spec.label)))?;
        if guard.is_none() {
            let rt = ensure_ort_runtime()?;
            paths.validate(spec)?;
            let built = init(rt, paths, default_intra_threads())?;
            *guard = Some(built);
        }
        let sessions = guard.as_mut().ok_or_else(|| {
            WaytransError::Ocr(format!("{} sessions failed to initialize", spec.label))
        })?;
        op(sessions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SPEC: ModelSpec = ModelSpec {
        label: "TestORT",
        subdir: "test_ort",
        dir_env: "WAYTRANS_TEST_ORT_DIR",
        det_url_env: "WAYTRANS_TEST_ORT_DET_URL",
        rec_url_env: "WAYTRANS_TEST_ORT_REC_URL",
        dict_url_env: "WAYTRANS_TEST_ORT_DICT_URL",
        default_det_url: "",
        default_rec_url: DEFAULT_REC_URL,
        default_dict_url: DEFAULT_DICT_URL,
        cli_engine_flag: "test",
    };

    #[test]
    fn model_paths_validate_reports_missing_files_with_spec_hints() {
        let missing = std::env::temp_dir().join("waytrans_nonexistent_ort_runtime_dir");
        let paths = ModelPaths::from_dir(&missing);
        let err = paths.validate(&TEST_SPEC).unwrap_err().to_string();
        assert!(err.contains("TestORT"));
        assert!(err.contains("det.onnx"));
        assert!(err.contains("WAYTRANS_TEST_ORT_DIR"));
        assert!(err.contains("--setup-models --ocr-engine test"));
    }

    #[test]
    fn apply_rgb_masks_cow_borrows_when_empty_and_zeroes_masked_region() {
        let frame = Frame::new(100, 50, vec![200u8; 100 * 50 * 3]);
        let borrowed = apply_rgb_masks_cow(&frame, &[]);
        assert!(matches!(borrowed, Cow::Borrowed(_)));

        let masked = apply_rgb_masks(&frame, &[Rect::from_xywh(10, 10, 20, 10)]);
        let inside_idx = ((15 * 100 + 15) * 3) as usize;
        let outside_idx = ((2 * 100 + 2) * 3) as usize;
        assert_eq!(&masked.rgb[inside_idx..inside_idx + 3], &[0, 0, 0]);
        assert_eq!(&masked.rgb[outside_idx..outside_idx + 3], &[200, 200, 200]);
    }

    #[test]
    fn decodes_japanese_ctc_logits_collapsing_blanks_and_repeats() {
        let dict = vec!["明".to_string(), "日".to_string(), "は".to_string()];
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
    fn parses_rec_output_tensor_shapes() {
        assert_eq!(parse_rec_logits_shape(&[1, 40, 4400]).unwrap(), (40, 4400));
        assert_eq!(parse_rec_logits_shape(&[40, 4400]).unwrap(), (40, 4400));
        assert!(parse_rec_logits_shape(&[1, 1, 40, 4400]).is_err());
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
            "expected leading chevron trimmed before x=50, got {:?}",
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
        assert_eq!(preserved, rect);
    }

    #[test]
    fn missing_ort_runtime_error_mentions_onnxruntime_cpu_and_ort_dylib_path() {
        let candidates = vec![
            (true, "/nonexistent/custom-ort.so".to_string()),
            (false, "/nonexistent/default-ort.so".to_string()),
        ];
        let err = probe_ort_candidates(&candidates)
            .expect_err("nonexistent ORT candidates must fail")
            .to_string();
        assert!(
            err.contains("onnxruntime-cpu") && err.contains("sudo pacman -S onnxruntime-cpu"),
            "error must include Arch/CachyOS onnxruntime-cpu hint; got: {err}"
        );
        assert!(
            err.contains("ORT_DYLIB_PATH"),
            "error must include ORT_DYLIB_PATH hint; got: {err}"
        );
        assert!(
            err.contains("/nonexistent/custom-ort.so"),
            "error must preserve explicit ORT_DYLIB_PATH candidate failure; got: {err}"
        );
    }
}
