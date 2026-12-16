use crate::layout::{
    cluster_text_lines_with_frame, is_valid_japanese_dialogue, is_valid_text_line,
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

    eprintln!(
        "DEBUG-OCR raw_lines={:?}",
        lines.iter().map(|l| (l.text.clone(), l.conf)).collect::<Vec<_>>()
    );

    let sl = source_lang.to_ascii_lowercase();
    let is_ja = matches!(sl.as_str(), "ja" | "jp" | "jpn");

    if is_ja {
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
    eprintln!(
        "DEBUG-OCR blocks={:?}",
        blocks.iter().map(|b| b.combined_text.clone()).collect::<Vec<_>>()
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
}
