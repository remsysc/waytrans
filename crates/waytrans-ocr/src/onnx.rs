use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use libloading::Library;
use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result, WaytransError};

const DET_MAX_SIDE: u32 = 960;
const REC_TARGET_HEIGHT: u32 = 48;
const REC_MAX_WIDTH: u32 = 640;
const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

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
                "ONNX OCR models not found: {}. Place det.onnx, rec.onnx, and dict.txt in {} or set WAYTRANS_ONNX_MODEL_DIR.",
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

/// Erase masked regions (such as active overlay pills on self-capturing backends) from raw RGB bytes.
pub fn apply_rgb_masks(frame: &Frame, mask_rects: &[Rect]) -> Frame {
    if mask_rects.is_empty() || frame.width == 0 || frame.height == 0 {
        return frame.clone();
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
    Frame::new(frame.width, frame.height, rgb)
}

fn round_up_32(v: u32) -> u32 {
    v.max(32).div_ceil(32) * 32
}

/// Resize raw RGB frame to DBNet-compatible multiple-of-32 NCHW tensor with ImageNet normalization.
pub fn preprocess_det_frame(frame: &Frame, mask_rects: &[Rect]) -> DetTensor {
    let masked = apply_rgb_masks(frame, mask_rects);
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
            let pad_x = 4;
            let pad_y = 2;
            let left = ((min_x as f32 * inv_sx).floor() as i32 - pad_x).clamp(0, frame_w as i32 - 1);
            let top = ((min_y as f32 * inv_sy).floor() as i32 - pad_y).clamp(0, frame_h as i32 - 1);
            let right =
                (((max_x + 1) as f32 * inv_sx).ceil() as i32 + pad_x).clamp(left + 1, frame_w as i32);
            let bottom =
                (((max_y + 1) as f32 * inv_sy).ceil() as i32 + pad_y).clamp(top + 1, frame_h as i32);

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
                // Softmax probability for the argmax class.
                let mut denom = 0.0f32;
                for &v in row {
                    denom += (v - best_val).exp();
                }
                let prob = if denom > 0.0 { 1.0 / denom } else { 0.0 };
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

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "C" fn(version: u32) -> *const c_void,
    get_version_string: unsafe extern "C" fn() -> *const c_char,
}

struct OrtRuntimeLib {
    _lib: Library,
    version: String,
}

unsafe impl Send for OrtRuntimeLib {}
unsafe impl Sync for OrtRuntimeLib {}

static ORT_LIB: OnceLock<OrtRuntimeLib> = OnceLock::new();

fn load_ort_runtime() -> Result<&'static OrtRuntimeLib> {
    if let Some(rt) = ORT_LIB.get() {
        return Ok(rt);
    }

    #[cfg(target_os = "windows")]
    let candidates = ["onnxruntime.dll"];
    #[cfg(not(target_os = "windows"))]
    let candidates = ["libonnxruntime.so.1", "libonnxruntime.so"];

    let mut last_err = String::new();
    for name in candidates {
        match unsafe { Library::new(name) } {
            Ok(lib) => unsafe {
                let get_base = lib
                    .get::<unsafe extern "C" fn() -> *const OrtApiBase>(b"OrtGetApiBase\0")
                    .map_err(|e| WaytransError::Ocr(format!("Invalid ONNX Runtime library: {e}")))?;
                let base_ptr = get_base();
                if base_ptr.is_null() {
                    return Err(WaytransError::Ocr("OrtGetApiBase returned null".into()));
                }
                let ver_ptr = ((*base_ptr).get_version_string)();
                let version = if ver_ptr.is_null() {
                    "unknown".to_string()
                } else {
                    CStr::from_ptr(ver_ptr).to_string_lossy().into_owned()
                };
                return Ok(ORT_LIB.get_or_init(|| OrtRuntimeLib { _lib: lib, version }));
            },
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    Err(WaytransError::Ocr(format!(
        "ONNX Runtime shared library not found ({last_err}). Install onnxruntime (libonnxruntime.so / onnxruntime.dll) to use `--ocr-engine onnx`."
    )))
}

/// ONNX Runtime scene-text OCR backend operating directly on raw RGB frames.
pub struct OnnxOcr {
    paths: OnnxModelPaths,
}

impl OnnxOcr {
    pub fn new(model_dir: Option<PathBuf>) -> Self {
        let dir = model_dir.unwrap_or_else(OnnxModelPaths::default_dir);
        Self {
            paths: OnnxModelPaths::from_dir(&dir),
        }
    }

    pub fn model_paths(&self) -> &OnnxModelPaths {
        &self.paths
    }

    pub fn check_available(&self) -> Result<String> {
        let rt = load_ort_runtime()?;
        self.paths.validate()?;
        Ok(rt.version.clone())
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
        _min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        let rt_version = self.check_available()?;
        let _dict = load_dictionary(&self.paths.dict_file)?;
        let _det_tensor = preprocess_det_frame(frame, mask_rects);
        Err(WaytransError::Ocr(format!(
            "ONNX Runtime {rt_version} and models detected at {}, but operator model-graph I/O binding sign-off is required before live inference (see issue #15).",
            self.paths.det_model.display()
        )))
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
    }
}
