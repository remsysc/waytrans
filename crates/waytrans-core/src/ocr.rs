use tracing::debug;

use crate::layout::{
    cluster_text_lines_with_frame, is_valid_japanese_dialogue, is_valid_text_line,
    sanitize_japanese_ocr_line,
};
use crate::types::{DialogueBlock, Frame, OcrEngine, Rect, Result};

/// Run OCR on a raw RGB frame with optional mask rectangles, filter non-dialogue noise,
/// and cluster lines into anchored dialogue/menu blocks.
///
/// Each `OcrEngine` implementation owns its own preprocessing and refinement
/// (for example, `TesseractOcr` performs binarization and PSM-6 crop refinement internally,
/// while neural backends consume raw RGB pixels directly).
pub fn read_blocks_from_frame(
    ocr: &dyn OcrEngine,
    frame: &Frame,
    source_lang: &str,
    psm: i32,
    mask_rects: &[Rect],
    min_confidence: f32,
    min_line_confidence: f32,
) -> Result<Vec<DialogueBlock>> {
    if frame.width == 0 || frame.height == 0 || frame.rgb.is_empty() {
        return Ok(Vec::new());
    }

    let mut lines = ocr.read_lines(
        frame,
        mask_rects,
        source_lang,
        psm,
        min_confidence,
        min_line_confidence,
    )?;

    debug!(
        raw_lines = ?lines.iter().map(|l| (&l.text, l.conf)).collect::<Vec<_>>(),
        "OCR raw lines"
    );

    let sl = source_lang.to_ascii_lowercase();
    let is_ja = matches!(sl.as_str(), "ja" | "jp" | "jpn");

    if is_ja {
        for line in &mut lines {
            line.text = sanitize_japanese_ocr_line(&line.text);
        }
        lines.retain(|l| is_valid_japanese_dialogue(&l.text, false));
    } else {
        lines.retain(|l| is_valid_text_line(&l.text, source_lang));
    }

    let mut blocks = cluster_text_lines_with_frame(&lines, Some(frame));
    if is_ja {
        blocks.retain(|b| is_valid_japanese_dialogue(&b.combined_text, true));
    } else {
        blocks.retain(|b| is_valid_text_line(&b.combined_text, source_lang));
    }
    debug!(
        blocks = ?blocks.iter().map(|b| &b.combined_text).collect::<Vec<_>>(),
        "OCR filtered blocks"
    );
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OcrLine;
    use std::sync::Mutex;

    struct RecordingRawOcr {
        seen_rgb_len: Mutex<usize>,
        seen_masks: Mutex<Vec<Rect>>,
    }

    impl OcrEngine for RecordingRawOcr {
        fn read_lines(
            &self,
            frame: &Frame,
            mask_rects: &[Rect],
            _lang: &str,
            _psm: i32,
            _min_confidence: f32,
            _min_line_confidence: f32,
        ) -> Result<Vec<OcrLine>> {
            *self.seen_rgb_len.lock().unwrap() = frame.rgb.len();
            *self.seen_masks.lock().unwrap() = mask_rects.to_vec();
            Ok(vec![OcrLine {
                text: "明日は日曜だし、集合な".to_string(),
                left: 100,
                top: 200,
                width: 320,
                height: 28,
                conf: 92.0,
            }])
        }
    }

    #[test]
    fn passes_raw_rgb_frame_and_masks_directly_to_ocr_engine() {
        let frame = Frame::new(64, 32, vec![128u8; 64 * 32 * 3]);
        let masks = vec![Rect::from_xywh(4, 6, 20, 10)];
        let ocr = RecordingRawOcr {
            seen_rgb_len: Mutex::new(0),
            seen_masks: Mutex::new(Vec::new()),
        };

        let blocks = read_blocks_from_frame(&ocr, &frame, "ja", 11, &masks, 30.0, 62.0).unwrap();
        assert_eq!(*ocr.seen_rgb_len.lock().unwrap(), 64 * 32 * 3);
        assert_eq!(*ocr.seen_masks.lock().unwrap(), masks);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].combined_text, "明日は日曜だし、集合な");
    }

    struct StaticLinesOcr(Vec<OcrLine>);

    impl OcrEngine for StaticLinesOcr {
        fn read_lines(
            &self,
            _frame: &Frame,
            _mask_rects: &[Rect],
            _lang: &str,
            _psm: i32,
            _min_confidence: f32,
            _min_line_confidence: f32,
        ) -> Result<Vec<OcrLine>> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn sanitizes_ocr_edge_border_artifacts_without_admitting_ui_noise() {
        let frame = Frame::new(1280, 720, vec![30u8; 1280 * 720 * 3]);
        let ocr = StaticLinesOcr(vec![
            OcrLine {
                text: "[部屋で見てみる".into(),
                left: 120,
                top: 120,
                width: 380,
                height: 48,
                conf: 95.0,
            },
            OcrLine {
                text: "岡部倫太郎)".into(),
                left: 120,
                top: 260,
                width: 240,
                height: 48,
                conf: 94.0,
            },
            OcrLine {
                text: "[HP]".into(),
                left: 900,
                top: 40,
                width: 80,
                height: 24,
                conf: 92.0,
            },
            OcrLine {
                text: "ナルデン4519]61".into(),
                left: 120,
                top: 400,
                width: 300,
                height: 40,
                conf: 80.0,
            },
        ]);

        let blocks = read_blocks_from_frame(&ocr, &frame, "ja", 11, &[], 30.0, 62.0).unwrap();
        let texts: Vec<&str> = blocks.iter().map(|b| b.combined_text.as_str()).collect();
        assert_eq!(texts, vec!["部屋で見てみる", "岡部倫太郎"]);
    }
}
