use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ort::session::Session;
use ort::value::Tensor;
use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result, WaytransError};

use crate::onnx::{
    apply_rgb_masks, ctc_decode, download_file_atomic, ensure_ort_runtime, load_dictionary,
    load_onnx_session, parse_rec_logits_shape, preprocess_rec_crop,
};

const MEIKI_DET_WIDTH: u32 = 960;
const MEIKI_DET_HEIGHT: u32 = 544;
const MEIKI_DET_THRESHOLD: f32 = 0.55;

const DEFAULT_MEIKI_DET_URL: &str =
    "https://huggingface.co/rtr46/meiki.text.detect.v0/resolve/main/meiki.text.detect.v0.1.960x544.onnx";
const DEFAULT_MEIKI_REC_URL: &str =
    "https://huggingface.co/breezedeus/cnocr-ppocr-japan_PP-OCRv3/resolve/main/japan_PP-OCRv3_rec_infer.onnx";
const DEFAULT_MEIKI_DICT_URL: &str =
    "https://raw.githubusercontent.com/PaddlePaddle/PaddleOCR/main/ppocr/utils/dict/japan_dict.txt";

/// Paths to the MeikiOCR D-FINE detector (`det.onnx`), recognizer (`rec.onnx`), and dictionary (`dict.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeikiModelPaths {
    pub det_model: PathBuf,
    pub rec_model: PathBuf,
    pub dict_file: PathBuf,
}

impl MeikiModelPaths {
    pub fn from_dir(dir: &Path) -> Self {
        Self {
            det_model: dir.join("det.onnx"),
            rec_model: dir.join("rec.onnx"),
            dict_file: dir.join("dict.txt"),
        }
    }

    pub fn default_dir() -> PathBuf {
        if let Ok(p) = std::env::var("WAYTRANS_MEIKI_MODEL_DIR") {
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
            .join("meiki")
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
                "MeikiOCR models not found: {}. Run `waytrans --setup-models --ocr-engine meiki`, place det.onnx/rec.onnx/dict.txt in {}, or set WAYTRANS_MEIKI_MODEL_DIR.",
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

/// Download MeikiOCR D-FINE detector + Japanese recognizer + dictionary into the model directory.
pub fn setup_meiki_models(model_dir: Option<&Path>) -> Result<MeikiModelPaths> {
    let dir = model_dir
        .map(PathBuf::from)
        .unwrap_or_else(MeikiModelPaths::default_dir);
    let paths = MeikiModelPaths::from_dir(&dir);

    let det_url = std::env::var("WAYTRANS_MEIKI_DET_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MEIKI_DET_URL.to_string());
    let rec_url = std::env::var("WAYTRANS_MEIKI_REC_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MEIKI_REC_URL.to_string());
    let dict_url = std::env::var("WAYTRANS_MEIKI_DICT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MEIKI_DICT_URL.to_string());

    println!("Setting up MeikiOCR models in {}...", dir.display());
    download_file_atomic(&det_url, &paths.det_model, 100_000)?;
    download_file_atomic(&rec_url, &paths.rec_model, 100_000)?;
    download_file_atomic(&dict_url, &paths.dict_file, 1_000)?;
    println!("MeikiOCR models ready.");
    Ok(paths)
}

#[derive(Debug, Clone)]
pub struct DfineDetTensor {
    pub data: Vec<f32>,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// Letterbox-resize raw RGB frame into `[0.0, 1.0]` NCHW tensor for D-FINE detection.
pub fn preprocess_dfine_det_frame(
    frame: &Frame,
    mask_rects: &[Rect],
    target_w: u32,
    target_h: u32,
) -> DfineDetTensor {
    let masked = apply_rgb_masks(frame, mask_rects);
    let src_w = masked.width.max(1);
    let src_h = masked.height.max(1);
    let dst_w = target_w.max(32);
    let dst_h = target_h.max(32);

    let scale = (dst_w as f32 / src_w as f32).min(dst_h as f32 / src_h as f32);
    let resized_w = ((src_w as f32 * scale).round() as u32).clamp(1, dst_w);
    let resized_h = ((src_h as f32 * scale).round() as u32).clamp(1, dst_h);

    let plane = (dst_w * dst_h) as usize;
    let mut data = vec![0.0f32; plane * 3];

    for dy in 0..resized_h {
        let sy = (((dy as f32 + 0.5) / scale - 0.5).round() as i32)
            .clamp(0, src_h as i32 - 1) as u32;
        for dx in 0..resized_w {
            let sx = (((dx as f32 + 0.5) / scale - 0.5).round() as i32)
                .clamp(0, src_w as i32 - 1) as u32;
            let src_idx = ((sy * src_w + sx) * 3) as usize;
            let dst_idx = (dy * dst_w + dx) as usize;
            if src_idx + 2 < masked.rgb.len() {
                for c in 0..3 {
                    data[c * plane + dst_idx] = masked.rgb[src_idx + c] as f32 / 255.0;
                }
            }
        }
    }

    DfineDetTensor {
        data,
        width: dst_w,
        height: dst_h,
        scale,
    }
}

/// Extract text line bounding boxes from D-FINE `[x1, y1, x2, y2]` box predictions and confidence scores.
/// Accepts either normalized `[0..=1]` coordinates or letterboxed pixel coordinates `[0..=det_w, 0..=det_h]`.
pub fn extract_dfine_boxes(
    boxes: &[f32],
    scores: &[f32],
    scale: f32,
    det_w: u32,
    det_h: u32,
    frame_w: u32,
    frame_h: u32,
    threshold: f32,
) -> Vec<Rect> {
    if frame_w == 0 || frame_h == 0 || scale <= 0.0 || boxes.len() < 4 || scores.is_empty() {
        return Vec::new();
    }
    let count = scores.len().min(boxes.len() / 4);
    let is_normalized = boxes[..count * 4]
        .iter()
        .copied()
        .all(|v| (-0.05..=1.05).contains(&v));

    let mut out = Vec::new();
    for i in 0..count {
        let score = scores[i];
        if !score.is_finite() || score < threshold {
            continue;
        }
        let b = &boxes[i * 4..i * 4 + 4];
        let (mut x1, mut y1, mut x2, mut y2) = (b[0], b[1], b[2], b[3]);
        if is_normalized {
            x1 *= det_w as f32;
            y1 *= det_h as f32;
            x2 *= det_w as f32;
            y2 *= det_h as f32;
        }
        let inv_scale = 1.0 / scale;
        let left = (x1 * inv_scale).floor() as i32;
        let top = (y1 * inv_scale).floor() as i32;
        let right = (x2 * inv_scale).ceil() as i32;
        let bottom = (y2 * inv_scale).ceil() as i32;

        let left = left.clamp(0, frame_w as i32 - 1);
        let top = top.clamp(0, frame_h as i32 - 1);
        let right = right.clamp(left + 1, frame_w as i32);
        let bottom = bottom.clamp(top + 1, frame_h as i32);

        if right - left >= 8 && bottom - top >= 6 {
            out.push(Rect {
                left,
                top,
                right,
                bottom,
            });
        }
    }

    out.sort_by_key(|r| (r.top, r.left));
    out
}

struct MeikiSessions {
    det: Session,
    det_input_name: String,
    det_needs_orig_sizes: bool,
    rec: Session,
    rec_input_name: String,
    rec_output_name: String,
    dict: Vec<String>,
}

/// MeikiOCR engine using D-FINE text line detection + CTC Japanese recognition.
pub struct MeikiOcr {
    paths: MeikiModelPaths,
    sessions: Mutex<Option<MeikiSessions>>,
}

impl MeikiOcr {
    pub fn new(model_dir: Option<PathBuf>) -> Self {
        let dir = model_dir.unwrap_or_else(MeikiModelPaths::default_dir);
        Self {
            paths: MeikiModelPaths::from_dir(&dir),
            sessions: Mutex::new(None),
        }
    }

    pub fn model_paths(&self) -> &MeikiModelPaths {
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
            .map_err(|_| WaytransError::Ocr("MeikiOCR session mutex poisoned".into()))?;
        if guard.is_some() {
            return Ok(());
        }
        let rt = ensure_ort_runtime()?;
        self.paths.validate()?;
        let dict = load_dictionary(&self.paths.dict_file)?;
        let intra_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(2);
        let (det, det_input_name, _) =
            load_onnx_session(&rt.env, &self.paths.det_model, intra_threads)?;
        let det_needs_orig_sizes = det
            .inputs()
            .iter()
            .any(|i| i.name() == "orig_target_sizes");
        let (rec, rec_input_name, rec_output_name) =
            load_onnx_session(&rt.env, &self.paths.rec_model, intra_threads)?;
        *guard = Some(MeikiSessions {
            det,
            det_input_name,
            det_needs_orig_sizes,
            rec,
            rec_input_name,
            rec_output_name,
            dict,
        });
        Ok(())
    }
}

impl OcrEngine for MeikiOcr {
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
        let masked_frame = apply_rgb_masks(frame, mask_rects);
        let det_tensor =
            preprocess_dfine_det_frame(&masked_frame, &[], MEIKI_DET_WIDTH, MEIKI_DET_HEIGHT);

        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| WaytransError::Ocr("MeikiOCR session mutex poisoned".into()))?;
        let sessions = guard
            .as_mut()
            .ok_or_else(|| WaytransError::Ocr("MeikiOCR sessions failed to initialize".into()))?;

        let det_input = Tensor::from_array((
            [1usize, 3, det_tensor.height as usize, det_tensor.width as usize],
            det_tensor.data,
        ))
        .map_err(|e| WaytransError::Ocr(format!("Failed building Meiki det input: {e}")))?;

        let det_outputs = if sessions.det_needs_orig_sizes {
            let orig_sizes = Tensor::from_array((
                [1usize, 2],
                vec![det_tensor.width as i64, det_tensor.height as i64],
            ))
            .map_err(|e| WaytransError::Ocr(format!("Failed building orig_target_sizes: {e}")))?;
            sessions
                .det
                .run(ort::inputs![
                    sessions.det_input_name.as_str() => det_input,
                    "orig_target_sizes" => orig_sizes
                ])
                .map_err(|e| WaytransError::Ocr(format!("Meiki D-FINE inference failed: {e}")))?
        } else {
            sessions
                .det
                .run(ort::inputs![sessions.det_input_name.as_str() => det_input])
                .map_err(|e| WaytransError::Ocr(format!("Meiki D-FINE inference failed: {e}")))?
        };

        let mut boxes_vec: Option<Vec<f32>> = None;
        let mut scores_vec: Option<Vec<f32>> = None;
        for (name, val) in det_outputs.iter() {
            if let Ok((shape, data)) = val.try_extract_tensor::<f32>() {
                if name.contains("box") || shape.last() == Some(&4) {
                    boxes_vec = Some(data.to_vec());
                } else if name.contains("score") || shape.len() == 2 || shape.len() == 1 {
                    scores_vec = Some(data.to_vec());
                }
            }
        }
        drop(det_outputs);

        let (Some(raw_boxes), Some(raw_scores)) = (boxes_vec, scores_vec) else {
            return Err(WaytransError::Ocr(
                "Meiki D-FINE output did not contain expected boxes and scores tensors".into(),
            ));
        };

        let boxes = extract_dfine_boxes(
            &raw_boxes,
            &raw_scores,
            det_tensor.scale,
            det_tensor.width,
            det_tensor.height,
            frame.width,
            frame.height,
            MEIKI_DET_THRESHOLD,
        );
        if boxes.is_empty() {
            return Ok(Vec::new());
        }

        let mut lines = Vec::with_capacity(boxes.len());
        for rect in boxes {
            let h = rect.height().max(1);
            let pad_left = ((h as f32 * 0.04).round() as i32).clamp(1, 3);
            let pad_right = ((h as f32 * 0.16).round() as i32).clamp(4, 14);
            let pad_y = ((h as f32 * 0.08).round() as i32).clamp(2, 6);
            let padded = Rect {
                left: (rect.left - pad_left).clamp(0, frame.width as i32 - 1),
                top: (rect.top - pad_y).clamp(0, frame.height as i32 - 1),
                right: (rect.right + pad_right).clamp(rect.left + 1, frame.width as i32),
                bottom: (rect.bottom + pad_y).clamp(rect.top + 1, frame.height as i32),
            };
            let rec_tensor = preprocess_rec_crop(&masked_frame, padded);
            let rec_input = Tensor::from_array((
                [1usize, 3, rec_tensor.height as usize, rec_tensor.width as usize],
                rec_tensor.data,
            ))
            .map_err(|e| WaytransError::Ocr(format!("Failed building Meiki rec input: {e}")))?;

            let rec_outputs = sessions
                .rec
                .run(ort::inputs![sessions.rec_input_name.as_str() => rec_input])
                .map_err(|e| WaytransError::Ocr(format!("Meiki rec inference failed: {e}")))?;

            let rec_val = rec_outputs
                .get(sessions.rec_output_name.as_str())
                .ok_or_else(|| {
                    WaytransError::Ocr(format!(
                        "Missing recognizer output tensor '{}'",
                        sessions.rec_output_name
                    ))
                })?;
            let (rec_shape, rec_data) = rec_val
                .try_extract_tensor::<f32>()
                .map_err(|e| WaytransError::Ocr(format!("Failed extracting Meiki rec output: {e}")))?;
            let (steps, classes) = parse_rec_logits_shape(rec_shape)?;
            let (text, conf) = ctc_decode(rec_data, steps, classes, &sessions.dict);
            if !text.is_empty() && conf >= min_line_confidence {
                lines.push(OcrLine {
                    text,
                    left: rect.left,
                    top: rect.top,
                    width: rect.width(),
                    height: rect.height(),
                    conf,
                });
            }
        }

        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DynamicOcr, OcrBackendKind};

    #[test]
    fn letterbox_preprocess_preserves_aspect_ratio_and_masks_region() {
        let mut frame = Frame::new(1920, 1080, vec![200u8; 1920 * 1080 * 3]);
        let tensor = preprocess_dfine_det_frame(
            &frame,
            &[Rect::from_xywh(10, 10, 100, 50)],
            MEIKI_DET_WIDTH,
            MEIKI_DET_HEIGHT,
        );
        assert_eq!(tensor.width, 960);
        assert_eq!(tensor.height, 544);
        assert!((tensor.scale - 0.5).abs() < 1e-4);
        // Masked pixel at (20, 20) maps to (10, 10) in det space -> 0.0
        assert_eq!(tensor.data[10 * 960 + 10], 0.0);
        frame.rgb[0] = 200;
    }

    #[test]
    fn extract_dfine_boxes_supports_pixel_and_normalized_coords() {
        let pixel_boxes = [50.0, 200.0, 450.0, 240.0, 10.0, 10.0, 30.0, 20.0];
        let scores = [0.92, 0.25];
        let rects = extract_dfine_boxes(
            &pixel_boxes,
            &scores,
            0.5,
            960,
            544,
            1920,
            1080,
            MEIKI_DET_THRESHOLD,
        );
        assert_eq!(rects, vec![Rect::from_xywh(100, 400, 800, 80)]);

        let norm_boxes = [0.1, 0.5, 0.6, 0.75];
        let norm_scores = [0.88];
        let norm_rects = extract_dfine_boxes(
            &norm_boxes,
            &norm_scores,
            1.0,
            1000,
            1000,
            1000,
            1000,
            MEIKI_DET_THRESHOLD,
        );
        assert_eq!(norm_rects, vec![Rect::from_xywh(100, 500, 500, 250)]);
    }

    #[test]
    fn dynamic_ocr_meiki_routes_check_available_and_missing_models() {
        let dir = std::env::temp_dir().join(format!("waytrans-meiki-test-{}", std::process::id()));
        let ocr = DynamicOcr::new(OcrBackendKind::Meiki, true, true, Some(dir));
        assert_eq!(ocr.backend_name(), "meiki");
        let err = ocr.check_available().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("MeikiOCR") || msg.contains("ONNX Runtime"),
            "unexpected error: {msg}"
        );
    }
}
