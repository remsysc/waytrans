use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use ort::session::Session;
use ort::value::Tensor;
use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result, WaytransError};

pub use crate::ort_runtime::{
    apply_rgb_masks, ctc_decode, load_dictionary, preprocess_rec_crop, ModelPaths as OnnxModelPaths,
    RecTensor,
};
use crate::ort_runtime::{
    apply_rgb_masks_cow, check_ort_available, load_onnx_session, run_rec_batch, setup_models,
    LazyOrtSessions, ModelSpec, DEFAULT_DICT_URL, DEFAULT_REC_URL,
};

const DET_MAX_SIDE: u32 = 960;
const DET_PROB_THRESHOLD: f32 = 0.3;
const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

const DEFAULT_DET_URL: &str =
    "https://huggingface.co/SWHL/RapidOCR/resolve/main/PP-OCRv4/ch_PP-OCRv4_det_infer.onnx";

pub const ONNX_MODEL_SPEC: ModelSpec = ModelSpec {
    label: "ONNX OCR",
    subdir: "onnx",
    dir_env: "WAYTRANS_ONNX_MODEL_DIR",
    det_url_env: "WAYTRANS_ONNX_DET_URL",
    rec_url_env: "WAYTRANS_ONNX_REC_URL",
    dict_url_env: "WAYTRANS_ONNX_DICT_URL",
    default_det_url: DEFAULT_DET_URL,
    default_rec_url: DEFAULT_REC_URL,
    default_dict_url: DEFAULT_DICT_URL,
    cli_engine_flag: "onnx",
};

pub fn setup_onnx_models(model_dir: Option<&Path>) -> Result<OnnxModelPaths> {
    setup_models(&ONNX_MODEL_SPEC, model_dir)
}

#[derive(Debug, Clone)]
pub struct DetTensor {
    pub data: Vec<f32>,
    pub width: u32,
    pub height: u32,
    pub scale_x: f32,
    pub scale_y: f32,
}

fn round_up_32(v: u32) -> u32 {
    v.max(32).div_ceil(32) * 32
}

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

struct OnnxSessions {
    det: Session,
    det_input_name: String,
    det_output_name: String,
    rec: Session,
    rec_input_name: String,
    rec_output_name: String,
    dict: Vec<String>,
}

pub struct OnnxOcr {
    paths: OnnxModelPaths,
    sessions: LazyOrtSessions<OnnxSessions>,
}

impl OnnxOcr {
    pub fn new(model_dir: Option<PathBuf>) -> Self {
        let dir = model_dir.unwrap_or_else(|| OnnxModelPaths::default_dir(&ONNX_MODEL_SPEC));
        Self {
            paths: OnnxModelPaths::from_dir(&dir),
            sessions: LazyOrtSessions::new(),
        }
    }

    pub fn model_paths(&self) -> &OnnxModelPaths {
        &self.paths
    }

    pub fn check_available(&self) -> Result<String> {
        check_ort_available(&self.paths, &ONNX_MODEL_SPEC)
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
        let masked_frame = apply_rgb_masks_cow(frame, mask_rects);
        let det_tensor = preprocess_det_frame(&masked_frame, &[]);

        self.sessions.with_initialized(
            &self.paths,
            &ONNX_MODEL_SPEC,
            |rt, paths, intra_threads| {
                let dict = load_dictionary(&paths.dict_file)?;
                let (det, det_input_name, det_output_name) =
                    load_onnx_session(&rt.env, &paths.det_model, intra_threads)?;
                let (rec, rec_input_name, rec_output_name) =
                    load_onnx_session(&rt.env, &paths.rec_model, intra_threads)?;
                Ok(OnnxSessions {
                    det,
                    det_input_name,
                    det_output_name,
                    rec,
                    rec_input_name,
                    rec_output_name,
                    dict,
                })
            },
            |sessions| {
                let det_input = Tensor::from_array((
                    [1usize, 3, det_tensor.height as usize, det_tensor.width as usize],
                    det_tensor.data,
                ))
                .map_err(|e| {
                    WaytransError::Ocr(format!("Failed building det input tensor: {e}"))
                })?;

                let det_outputs = sessions
                    .det
                    .run(ort::inputs![sessions.det_input_name.as_str() => det_input])
                    .map_err(|e| {
                        WaytransError::Ocr(format!("ONNX detector inference failed: {e}"))
                    })?;

                let det_val = det_outputs
                    .get(sessions.det_output_name.as_str())
                    .ok_or_else(|| {
                        WaytransError::Ocr(format!(
                            "Missing detector output tensor '{}'",
                            sessions.det_output_name
                        ))
                    })?;
                let (det_shape, det_data) = det_val.try_extract_tensor::<f32>().map_err(|e| {
                    WaytransError::Ocr(format!("Failed extracting detector output: {e}"))
                })?;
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
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pads_det_tensor_to_multiple_of_32_and_masks_region() {
        let frame = Frame::new(100, 50, vec![200u8; 100 * 50 * 3]);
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
    fn reports_clear_actionable_error_when_models_missing() {
        let missing_dir = std::env::temp_dir().join("waytrans_nonexistent_onnx_dir_15");
        let ocr = OnnxOcr::new(Some(missing_dir));
        let err = ocr
            .model_paths()
            .validate(&ONNX_MODEL_SPEC)
            .unwrap_err()
            .to_string();
        assert!(err.contains("det.onnx"));
        assert!(err.contains("WAYTRANS_ONNX_MODEL_DIR"));
        assert!(err.contains("--setup-models --ocr-engine onnx"));
    }

    #[test]
    fn parses_det_output_tensor_shapes() {
        assert_eq!(
            parse_det_prob_map_shape(&[1, 1, 320, 640]).unwrap(),
            (640, 320)
        );
        assert_eq!(parse_det_prob_map_shape(&[1, 320, 640]).unwrap(), (640, 320));
        assert_eq!(parse_det_prob_map_shape(&[320, 640]).unwrap(), (640, 320));
        assert!(parse_det_prob_map_shape(&[1, 3, 320, 640]).is_err());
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
        assert!(paths.validate(&ONNX_MODEL_SPEC).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
