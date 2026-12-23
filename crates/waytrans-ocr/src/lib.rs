pub mod meiki;
pub mod model_io;
pub mod onnx;
pub mod ort_runtime;
pub mod tesseract;

use std::path::PathBuf;

use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result};

pub use meiki::{setup_meiki_models, MeikiModelPaths, MeikiOcr};
pub use onnx::{setup_onnx_models, OnnxModelPaths, OnnxOcr};
pub use ort_runtime::{setup_models, ModelPaths, ModelSpec};
pub use tesseract::{setup_japanese_models, TesseractOcr};
pub use waytrans_core::ocr::read_blocks_from_frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OcrBackendKind {
    #[default]
    Auto,
    Tesseract,
    Onnx,
    Meiki,
}

pub enum DynamicOcr {
    Tesseract(TesseractOcr),
    Onnx(OnnxOcr),
    Meiki(MeikiOcr),
}

impl DynamicOcr {
    pub fn new(
        kind: OcrBackendKind,
        fast_mode: bool,
        horizontal_only: bool,
        onnx_model_dir: Option<PathBuf>,
    ) -> Self {
        match kind {
            OcrBackendKind::Auto => {
                let meiki = MeikiOcr::new(onnx_model_dir.clone());
                if meiki.check_available().is_ok() {
                    return Self::Meiki(meiki);
                }
                let onnx = OnnxOcr::new(onnx_model_dir);
                if onnx.check_available().is_ok() {
                    return Self::Onnx(onnx);
                }
                Self::Tesseract(TesseractOcr::new(fast_mode, horizontal_only))
            }
            OcrBackendKind::Tesseract => Self::Tesseract(TesseractOcr::new(fast_mode, horizontal_only)),
            OcrBackendKind::Onnx => Self::Onnx(OnnxOcr::new(onnx_model_dir)),
            OcrBackendKind::Meiki => Self::Meiki(MeikiOcr::new(onnx_model_dir)),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Tesseract(_) => "tesseract",
            Self::Onnx(_) => "onnx",
            Self::Meiki(_) => "meiki",
        }
    }

    pub fn check_available(&self) -> Result<String> {
        match self {
            Self::Tesseract(t) => t.check_available().map(|_| "tesseract".to_string()),
            Self::Onnx(o) => o.check_available(),
            Self::Meiki(m) => m.check_available(),
        }
    }
}

impl OcrEngine for DynamicOcr {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        lang: &str,
        psm: i32,
        min_confidence: f32,
        min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>> {
        match self {
            Self::Tesseract(t) => {
                t.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
            Self::Onnx(o) => {
                o.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
            Self::Meiki(m) => {
                m.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_ocr_falls_back_to_tesseract_when_neural_models_missing() {
        let missing = PathBuf::from("/nonexistent/waytrans-test-models-dir");
        let ocr = DynamicOcr::new(OcrBackendKind::Auto, false, false, Some(missing));
        assert_eq!(ocr.backend_name(), "tesseract");
    }
}
