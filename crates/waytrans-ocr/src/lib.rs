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

enum DynamicOcrBackend {
    Tesseract(TesseractOcr),
    Onnx(OnnxOcr),
    Meiki(MeikiOcr),
}

pub struct DynamicOcr {
    backend: DynamicOcrBackend,
    fallback_warning: Option<String>,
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
                let meiki_err = match meiki.check_available() {
                    Ok(_) => {
                        return Self {
                            backend: DynamicOcrBackend::Meiki(meiki),
                            fallback_warning: None,
                        };
                    }
                    Err(err) => err.to_string(),
                };
                let onnx = OnnxOcr::new(onnx_model_dir);
                let onnx_err = match onnx.check_available() {
                    Ok(_) => {
                        return Self {
                            backend: DynamicOcrBackend::Onnx(onnx),
                            fallback_warning: None,
                        };
                    }
                    Err(err) => err.to_string(),
                };
                let warning = format!(
                    "Auto OCR falling back to tesseract (meiki unavailable: {meiki_err}; onnx unavailable: {onnx_err})"
                );
                tracing::warn!("{warning}");
                Self {
                    backend: DynamicOcrBackend::Tesseract(TesseractOcr::new(
                        fast_mode,
                        horizontal_only,
                    )),
                    fallback_warning: Some(warning),
                }
            }
            OcrBackendKind::Tesseract => Self {
                backend: DynamicOcrBackend::Tesseract(TesseractOcr::new(
                    fast_mode,
                    horizontal_only,
                )),
                fallback_warning: None,
            },
            OcrBackendKind::Onnx => Self {
                backend: DynamicOcrBackend::Onnx(OnnxOcr::new(onnx_model_dir)),
                fallback_warning: None,
            },
            OcrBackendKind::Meiki => Self {
                backend: DynamicOcrBackend::Meiki(MeikiOcr::new(onnx_model_dir)),
                fallback_warning: None,
            },
        }
    }

    pub fn backend_name(&self) -> &'static str {
        match self.backend {
            DynamicOcrBackend::Tesseract(_) => "tesseract",
            DynamicOcrBackend::Onnx(_) => "onnx",
            DynamicOcrBackend::Meiki(_) => "meiki",
        }
    }

    pub fn fallback_warning(&self) -> Option<&str> {
        self.fallback_warning.as_deref()
    }

    pub fn check_available(&self) -> Result<String> {
        match &self.backend {
            DynamicOcrBackend::Tesseract(t) => t.check_available().map(|_| "tesseract".to_string()),
            DynamicOcrBackend::Onnx(o) => o.check_available(),
            DynamicOcrBackend::Meiki(m) => m.check_available(),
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
        match &self.backend {
            DynamicOcrBackend::Tesseract(t) => {
                t.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
            DynamicOcrBackend::Onnx(o) => {
                o.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
            DynamicOcrBackend::Meiki(m) => {
                m.read_lines(frame, mask_rects, lang, psm, min_confidence, min_line_confidence)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata};

    struct WarnCapture {
        messages: Arc<Mutex<Vec<String>>>,
    }

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.0 = value.to_string();
            }
        }
    }

    impl tracing::Subscriber for WarnCapture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() <= Level::WARN {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.messages.lock().unwrap().push(visitor.0);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn auto_ocr_falls_back_to_tesseract_when_neural_models_missing() {
        let missing = PathBuf::from("/nonexistent/waytrans-test-models-dir");
        let ocr = DynamicOcr::new(OcrBackendKind::Auto, false, false, Some(missing));
        assert_eq!(ocr.backend_name(), "tesseract");
    }

    #[test]
    fn auto_ocr_fallback_logs_warning_with_meiki_and_onnx_reasons() {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture {
            messages: Arc::clone(&messages),
        };
        let missing = PathBuf::from("/nonexistent/waytrans-test-models-dir");
        let ocr = tracing::subscriber::with_default(subscriber, || {
            DynamicOcr::new(OcrBackendKind::Auto, false, false, Some(missing))
        });
        assert_eq!(ocr.backend_name(), "tesseract");
        assert!(
            ocr.fallback_warning().is_some(),
            "DynamicOcr::fallback_warning() must record Auto fallback reason"
        );
        let captured = messages.lock().unwrap();
        assert!(
            !captured.is_empty(),
            "expected tracing::warn! when Auto OCR falls back to tesseract"
        );
        let joined = captured.join("\n");
        assert!(
            joined.contains("meiki") && joined.contains("onnx") && joined.contains("tesseract"),
            "warning must mention meiki, onnx, and tesseract fallback; got: {joined}"
        );

        let explicit_messages = Arc::new(Mutex::new(Vec::new()));
        let explicit_sub = WarnCapture {
            messages: Arc::clone(&explicit_messages),
        };
        let explicit = tracing::subscriber::with_default(explicit_sub, || {
            DynamicOcr::new(OcrBackendKind::Tesseract, false, false, None)
        });
        assert_eq!(explicit.backend_name(), "tesseract");
        assert!(explicit.fallback_warning().is_none());
        assert!(explicit_messages.lock().unwrap().is_empty());
    }
}
