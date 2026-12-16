pub mod meiki;
pub mod onnx;
pub mod tesseract;

use std::path::PathBuf;

use waytrans_core::{Frame, OcrEngine, OcrLine, Rect, Result};

pub use meiki::{setup_meiki_models, MeikiModelPaths, MeikiOcr};
pub use onnx::{setup_onnx_models, OnnxModelPaths, OnnxOcr};
pub use tesseract::{setup_japanese_models, TesseractOcr};
pub use waytrans_core::ocr::read_blocks_from_frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OcrBackendKind {
    #[default]
    Tesseract,
    Onnx,
    Meiki,
}

/// Runtime-selectable OCR engine backing `--ocr-engine tesseract|onnx|meiki`.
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

    pub fn check_available(&self) -> Result<()> {
        match self {
            Self::Tesseract(t) => t.check_available(),
            Self::Onnx(o) => o.check_available().map(|_| ()),
            Self::Meiki(m) => m.check_available().map(|_| ()),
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
