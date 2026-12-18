use waytrans_core::preprocess::preprocess_frame;
use waytrans_core::{Frame, OcrEngine, Rect};
use waytrans_ocr::TesseractOcr;

fn main() {
    let path = std::env::args().nth(1).expect("usage: dump_ocr <png>");
    let img = image::open(&path).expect("open png").to_rgb8();
    let frame = Frame::new(img.width(), img.height(), img.into_raw());

    let ocr = TesseractOcr::new(true, true);
    let pre = preprocess_frame(&frame, &[]);
    println!("preprocessed: {}x{} scale={}", pre.width, pre.height, pre.coord_scale);
    let out_path = std::env::args().nth(2);
    if let Some(out) = out_path {
        let mut rgb = Vec::with_capacity((pre.width * pre.height * 3) as usize);
        for &p in &pre.pixels {
            rgb.extend_from_slice(&[p, p, p]);
        }
        image::save_buffer(&out, &rgb, pre.width, pre.height, image::ExtendedColorType::Rgb8)
            .expect("save");
        println!("saved preprocessed to {out}");
    }

    let lines = ocr
        .read_lines(&frame, &[], "ja", 11, 30.0, 62.0)
        .expect("read_lines");
    println!("lines (psm11): {}", lines.len());
    for l in &lines {
        println!("  [{},{},{},{}] conf={} text={:?}", l.left, l.top, l.width, l.height, l.conf, l.text);
    }

    let blocks = waytrans_ocr::read_blocks_from_frame(&ocr, &frame, "ja", 11, &[], 30.0, 62.0)
        .expect("read_blocks_from_frame");
    println!("blocks: {}", blocks.len());
    for b in &blocks {
        println!("  [{},{},{},{}] text={:?}", b.left, b.top, b.right, b.bottom, b.combined_text);
    }

    let _ = Rect::from_xywh(0, 0, 1, 1);
}
