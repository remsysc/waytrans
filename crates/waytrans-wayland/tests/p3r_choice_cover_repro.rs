#![cfg(target_os = "linux")]

use cosmic_text::{FontSystem, SwashCache};
use tiny_skia::{Color, Pixmap};
use waytrans_core::appearance::OverlayAppearance;
use waytrans_core::diff::sample_text_block_style;
use waytrans_core::types::{Frame, MaskMode, OverlayItem, Rect};
use waytrans_wayland::overlay::{prepare_draw_items, render_item_to_pixmap};

fn p3r_white_bar_frame() -> (Frame, Rect) {
    let w = 1920usize;
    let h = 1080usize;
    let mut rgb = vec![0u8; w * h * 3];
    for px in rgb.chunks_exact_mut(3) {
        px.copy_from_slice(&[36, 38, 112]);
    }
    for y in 660..713 {
        for x in 1083..1515 {
            let i = (y * w + x) * 3;
            rgb[i..i + 3].copy_from_slice(&[246, 246, 248]);
        }
    }
    let rect = Rect::from_xywh(1200, 675, 200, 26);
    for gi in 0..7 {
        let gx0 = 1194 + gi * 30;
        for y in 671..704 {
            for x in gx0..(gx0 + 26).min(1406) {
                let bar = (y - 671) % 6 < 2;
                let stem = (x - gx0) % 9 < 3;
                if bar || stem {
                    let i = (y * w + x) * 3;
                    rgb[i..i + 3].copy_from_slice(&[22, 24, 110]);
                }
            }
        }
    }
    (Frame::new(w as u32, h as u32, rgb), rect)
}

fn count_pixels_outside_rect(pixmap: &Pixmap, cover: Rect) -> usize {
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let mut count = 0usize;
    for y in 0..ph {
        for x in 0..pw {
            if x >= cover.left && x < cover.right && y >= cover.top && y < cover.bottom {
                continue;
            }
            let a = pixmap.data()[((y * pw + x) * 4 + 3) as usize];
            if a > 32 {
                count += 1;
            }
        }
    }
    count
}

#[test]
fn p3r_choice_opaque_cover_hides_all_source_glyphs_and_contains_english_text() {
    let (frame, text_rect) = p3r_white_bar_frame();
    let style = sample_text_block_style(&frame, text_rect).expect("style sampled on white bar");
    let bar = Rect::from_xywh(1083, 660, 432, 53);
    assert!(
        style.surface_rect.is_some(),
        "surface_rect should detect the white choice bar"
    );

    let mut items = vec![OverlayItem {
        pos_x: text_rect.left,
        pos_y: text_rect.top,
        font_size: 24,
        max_width: text_rect.width(),
        est_height: text_rect.height(),
        actual_w: text_rect.width(),
        trans: "Let's go together".into(),
        src_left_mon: text_rect.left,
        src_w: text_rect.width(),
        src_top_mon: text_rect.top,
        src_bottom_mon: text_rect.bottom,
        bg_rgba: Some(style.bg_rgba),
        bg_gradient: style.bg_gradient,
        text_style: Some(style),
        mask_mode: MaskMode::OpaqueFill,
        bg_patch: None,
        is_speaker: false,
    }];
    let mut font_system = FontSystem::new();
    let mut swash_cache = SwashCache::new();
    let appearance = OverlayAppearance::default();
    let (prepared, _) = prepare_draw_items(
        &mut items,
        &[],
        (0, 0),
        frame.width as i32,
        frame.height as i32,
        &mut font_system,
        &appearance,
    );
    assert_eq!(prepared.len(), 1);
    let p = &prepared[0];

    let mut overlay = Pixmap::new(frame.width, frame.height).unwrap();
    overlay.fill(Color::TRANSPARENT);
    render_item_to_pixmap(
        &mut overlay,
        &mut font_system,
        &mut swash_cache,
        p,
        &appearance,
    );

    let mut canvas = frame.clone();
    for y in 0..frame.height as usize {
        for x in 0..frame.width as usize {
            let oi = (y * frame.width as usize + x) * 4;
            let oa = overlay.data()[oi + 3] as u32;
            if oa == 0 {
                continue;
            }
            let fi = (y * frame.width as usize + x) * 3;
            let inv = 255 - oa;
            for c in 0..3 {
                canvas.rgb[fi + c] =
                    ((overlay.data()[oi + c] as u32 * oa + canvas.rgb[fi + c] as u32 * inv + 127)
                        / 255) as u8;
            }
        }
    }

    let mut uncovered_dark = 0usize;
    for y in 660..713 {
        for x in 1083..1515 {
            let i = (y as usize * 1920 + x as usize) * 3;
            let oi = (y as usize * 1920 + x as usize) * 4;
            if frame.rgb[i] < 110 && overlay.data()[oi + 3] < 200 && canvas.rgb[i] < 110 {
                uncovered_dark += 1;
            }
        }
    }
    assert_eq!(
        uncovered_dark,
        0,
        "choice cover left {uncovered_dark} dark Japanese source-glyph pixels exposed on the white bar (cover x={}..{}, y={}..{}, surf={:?})",
        p.x,
        p.x + p.w,
        p.y,
        p.y + p.h,
        p.text_style.and_then(|s| s.surface_rect)
    );

    let cover = Rect::from_xywh(p.x, p.y, p.w, p.h);
    assert!(
        cover.left >= bar.left && cover.right <= bar.right + 2,
        "cover {cover:?} must stay within white bar {bar:?}"
    );
    assert_eq!(
        count_pixels_outside_rect(&overlay, cover),
        0,
        "rendered pixels must stay inside PreparedDraw cover rect {cover:?}"
    );
}

#[test]
fn ink_patch_fallback_never_draws_speaker_text_outside_painted_fill() {
    let surf = Rect::from_xywh(200, 500, 220, 44);
    let mut items = vec![OverlayItem {
        pos_x: 40,
        pos_y: 504,
        font_size: 20,
        max_width: 120,
        est_height: 32,
        actual_w: 120,
        trans: "Junpei Iori".into(),
        src_left_mon: 42,
        src_w: 60,
        src_top_mon: 504,
        src_bottom_mon: 528,
        bg_rgba: Some([34, 44, 180, 255]),
        bg_gradient: None,
        text_style: Some(waytrans_core::TextBlockStyle {
            bg_rgba: [34, 44, 180, 255],
            bg_gradient: None,
            fg_rgb: Some([245, 245, 250]),
            outline_rgba: None,
            surface_rect: Some(surf),
            ink_rect: None,
            centered_in_surface: true,
            busy_background: false,
        }),
        mask_mode: MaskMode::InkPatch,
        bg_patch: None,
        is_speaker: true,
    }];
    let mut font_system = FontSystem::new();
    let mut swash_cache = SwashCache::new();
    let appearance = OverlayAppearance::default();
    let (prepared, _) = prepare_draw_items(
        &mut items,
        &[],
        (0, 0),
        1280,
        720,
        &mut font_system,
        &appearance,
    );
    assert_eq!(prepared.len(), 1);
    let p = &prepared[0];
    let mut pixmap = Pixmap::new(1280, 720).unwrap();
    pixmap.fill(Color::TRANSPARENT);
    render_item_to_pixmap(
        &mut pixmap,
        &mut font_system,
        &mut swash_cache,
        p,
        &appearance,
    );

    let fx = p.x.max(surf.left + 1);
    let fy = p.y.max(surf.top + 1);
    let x1 = (p.x + p.w).min(surf.right - 1).max(fx + 1);
    let y1 = (p.y + p.h).min(surf.bottom - 1).max(fy + 1);
    let fill_rect = Rect {
        left: fx,
        top: fy,
        right: x1,
        bottom: y1,
    };
    assert_eq!(
        count_pixels_outside_rect(&pixmap, fill_rect),
        0,
        "InkPatch fallback must not render text pixels outside its painted fill {fill_rect:?} (prepared x={} w={})",
        p.x,
        p.w
    );
}
