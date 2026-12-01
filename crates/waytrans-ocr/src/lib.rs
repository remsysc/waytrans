pub mod tesseract;

use waytrans_core::layout::{
    cluster_text_lines, is_valid_japanese_dialogue, is_valid_text_line,
};
use waytrans_core::preprocess::preprocess_frame;
use waytrans_core::{DialogueBlock, Frame, OcrEngine, Rect, Result};

pub use tesseract::{setup_japanese_models, TesseractOcr};

fn crop_gray_region(
    pixels: &[u8],
    width: u32,
    height: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Vec<u8> {
    let cw = x1.saturating_sub(x0) as usize;
    let ch = y1.saturating_sub(y0) as usize;
    if cw == 0 || ch == 0 || x1 > width || y1 > height {
        return Vec::new();
    }
    let mut out = vec![255u8; cw * ch];
    let stride = width as usize;
    for row in 0..ch {
        let src_start = (y0 as usize + row) * stride + x0 as usize;
        let src_end = src_start + cw;
        if src_end <= pixels.len() {
            out[row * cw..(row + 1) * cw].copy_from_slice(&pixels[src_start..src_end]);
        }
    }
    out
}

pub fn read_blocks_from_frame(
    ocr: &dyn OcrEngine,
    frame: &Frame,
    source_lang: &str,
    psm: i32,
    mask_rects: &[Rect],
    min_confidence: f32,
    min_line_confidence: f32,
) -> Result<Vec<DialogueBlock>> {
    let pre = preprocess_frame(frame, mask_rects);
    if pre.width == 0 || pre.height == 0 {
        return Ok(Vec::new());
    }

    let mut lines = ocr.read_lines(
        &pre.pixels,
        pre.width,
        pre.height,
        source_lang,
        psm,
        min_confidence,
        min_line_confidence,
        pre.coord_scale,
    )?;

    let sl = source_lang.to_ascii_lowercase();
    let is_ja = matches!(sl.as_str(), "ja" | "jp" | "jpn");

    if is_ja {
        lines.retain(|l| is_valid_japanese_dialogue(&l.text, false));
    } else {
        lines.retain(|l| is_valid_text_line(&l.text, source_lang));
    }

    let mut blocks = cluster_text_lines(&lines);
    if is_ja && psm == 11 {
        let scale = pre.coord_scale.max(0.01);
        for block in &mut blocks {
            if block.width() < 180 || block.height() < 20 {
                continue;
            }
            let x0 = ((block.left as f64 * scale).floor() as i32 - 16)
                .clamp(0, pre.width as i32 - 1) as u32;
            let y0 = ((block.top as f64 * scale).floor() as i32 - 10)
                .clamp(0, pre.height as i32 - 1) as u32;
            let x1 = ((block.right as f64 * scale).ceil() as i32 + 16)
                .clamp(x0 as i32 + 1, pre.width as i32) as u32;
            let y1 = ((block.bottom as f64 * scale).ceil() as i32 + 10)
                .clamp(y0 as i32 + 1, pre.height as i32) as u32;
            let cw = x1 - x0;
            let ch = y1 - y0;
            if cw < 32 || ch < 12 {
                continue;
            }
            let crop = crop_gray_region(&pre.pixels, pre.width, pre.height, x0, y0, x1, y1);
            if let Ok(mut refined_lines) = ocr.read_lines(
                &crop,
                cw,
                ch,
                source_lang,
                6,
                min_confidence.min(25.0),
                50.0,
                pre.coord_scale,
            ) {
                let off_x = (x0 as f64 / scale).round() as i32;
                let off_y = (y0 as f64 / scale).round() as i32;
                for rl in &mut refined_lines {
                    rl.left += off_x;
                    rl.top += off_y;
                }
                refined_lines.retain(|l| is_valid_japanese_dialogue(&l.text, false));
                let refined_blocks = cluster_text_lines(&refined_lines);
                if refined_blocks.len() == 1 {
                    let candidate = &refined_blocks[0];
                    if is_valid_japanese_dialogue(&candidate.combined_text, true)
                        && candidate.combined_text.chars().count()
                            >= block.combined_text.chars().count()
                    {
                        block.combined_text = candidate.combined_text.clone();
                        block.lines = candidate.lines.clone();
                    }
                }
            }
        }
    }

    if is_ja {
        blocks.retain(|b| is_valid_japanese_dialogue(&b.combined_text, true));
    } else {
        blocks.retain(|b| is_valid_text_line(&b.combined_text, source_lang));
    }
    Ok(blocks)
}
