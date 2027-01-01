use std::sync::Arc;
use std::time::{Duration, Instant};

use waytrans_core::engine::{EngineConfig, EngineEffect, EngineEvent, SceneEngine};
use waytrans_core::scene::{ObservedBlock, PresentationStyle};
use waytrans_core::types::{
    BackgroundPatch, DialogueBlock, Frame, MaskMode, OcclusionMode, OcrLine, Rect,
};
use waytrans_core::vn_layout::BlockRole;

fn block(text: &str, left: i32, top: i32, w: i32, h: i32) -> DialogueBlock {
    let line = OcrLine {
        text: text.to_string(),
        left,
        top,
        width: w,
        height: h,
        conf: 95.0,
    };
    DialogueBlock {
        lines: vec![line],
        left,
        top,
        right: left + w,
        bottom: top + h,
        combined_text: text.to_string(),
        avg_line_height: h.max(1),
    }
}

fn engine_config() -> EngineConfig {
    EngineConfig {
        source_lang: "ja".into(),
        target_lang: "en".into(),
        occlusion_mode: OcclusionMode::Off,
        absence_threshold: 2,
        choice_absence_threshold: 2,
        retry_backoff: Duration::from_millis(500),
        scan_offset: (0, 0),
        scan_w: 1920,
        scan_h: 1080,
        mon_w: 1920,
        mon_h: 1080,
    }
}

fn observed(b: DialogueBlock, role: BlockRole, style: PresentationStyle) -> ObservedBlock {
    ObservedBlock {
        block: b,
        role,
        style,
        speaker: None,
    }
}

fn commit_first(
    engine: &mut SceneEngine,
    effects: Vec<EngineEffect>,
    translation: &str,
    now: Instant,
) {
    let fence = effects
        .into_iter()
        .find_map(|e| match e {
            EngineEffect::RequestTranslation(req) => Some(req.fence),
            _ => None,
        })
        .expect("expected translation request");
    engine.step(
        EngineEvent::TranslationCompleted {
            fence,
            translation: translation.to_string(),
            speaker: None,
        },
        now,
    );
}

#[test]
fn absent_nameplate_thin_strokes_evict_even_when_point_samples_miss_them() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let rect = Rect::from_xywh(545, 798, 107, 26);

    let base_bg = [36u8, 80, 150];
    let mut frame1 = Frame::new(1920, 1080, vec![0; 1920 * 1080 * 3]);
    for px in frame1.rgb.chunks_exact_mut(3) {
        px.copy_from_slice(&base_bg);
    }

    let x1 = rect.left;
    let y1 = rect.top;
    let x2 = rect.right;
    let y2 = rect.bottom;
    let cw = (x2 - x1) as f64;
    let ch = (y2 - y1) as f64;
    let mut point_samples = Vec::new();
    for sy in 0..16 {
        for sx in 0..16 {
            let fx = (x1 as f64 + ((sx as f64 + 0.5) * cw / 16.0)).floor() as i32;
            let fy = (y1 as f64 + ((sy as f64 + 0.5) * ch / 16.0)).floor() as i32;
            point_samples.push((fx, fy));
        }
    }

    let mut glyph_pixels = 0usize;
    for y in rect.top + 2..rect.bottom - 2 {
        for x in rect.left + 2..rect.right - 2 {
            if (x - rect.left) % 3 != 0 && (y - rect.top) % 2 != 0 {
                continue;
            }
            if point_samples.iter().any(|&(sx, sy)| sx == x && sy == y) {
                continue;
            }
            let i = (y as usize * 1920 + x as usize) * 3;
            frame1.rgb[i..i + 3].copy_from_slice(&[245, 245, 250]);
            glyph_pixels += 1;
        }
    }
    assert!(
        glyph_pixels > 400,
        "nameplate must contain substantial thin glyph ink"
    );

    let b = block("伊織 順平", 545, 798, 107, 26);
    let style = PresentationStyle {
        bg_rgba: Some([36, 80, 150, 255]),
        mask_mode: MaskMode::InkPatch,
        ..Default::default()
    };
    let effects = engine.step_with_frame(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![observed(b, BlockRole::Speaker, style)],
            viewport_w: 1920,
            viewport_h: 1080,
        },
        Some(&frame1),
        now,
    );
    commit_first(&mut engine, effects, "Junpei Iori", now);

    let mut frame2 = Frame::new(1920, 1080, vec![0; 1920 * 1080 * 3]);
    for px in frame2.rgb.chunks_exact_mut(3) {
        px.copy_from_slice(&base_bg);
    }

    for scan in 0..2 {
        engine.step_with_frame(
            EngineEvent::OcrObserved {
                epoch: engine.epoch(),
                blocks: Vec::new(),
                viewport_w: 1920,
                viewport_h: 1080,
            },
            Some(&frame2),
            now + Duration::from_millis(60 * (scan + 1)),
        );
    }
    assert!(
        engine.slots().is_empty(),
        "nameplate ghost must evict after 2 absent scans when thin strokes vanished; slots left = {}",
        engine.slots().len()
    );
}

#[test]
fn same_relation_refreshes_bg_patch_when_patch_content_changes_with_same_bg_color() {
    let now = Instant::now();
    let mut engine = SceneEngine::new(engine_config());
    let b = block("それで早く出発しようって話だけど", 635, 855, 475, 68);
    let patch_a = Arc::new(BackgroundPatch {
        left: 620,
        top: 850,
        width: 480,
        height: 72,
        rgb: vec![40; 480 * 72 * 3],
        mask: vec![255; 480 * 72],
    });
    let style_a = PresentationStyle {
        bg_rgba: Some([40, 40, 40, 255]),
        mask_mode: MaskMode::InkPatch,
        bg_patch: Some(patch_a),
        ..Default::default()
    };
    let effects = engine.step(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![observed(b.clone(), BlockRole::Dialogue, style_a.clone())],
            viewport_w: 1920,
            viewport_h: 1080,
        },
        now,
    );
    commit_first(&mut engine, effects, "Dialogue line", now);

    let patch_b = Arc::new(BackgroundPatch {
        left: 626,
        top: 852,
        width: 470,
        height: 70,
        rgb: vec![90; 470 * 70 * 3],
        mask: vec![200; 470 * 70],
    });
    let style_b = PresentationStyle {
        bg_patch: Some(Arc::clone(&patch_b)),
        ..style_a
    };
    engine.step(
        EngineEvent::OcrObserved {
            epoch: engine.epoch(),
            blocks: vec![observed(b, BlockRole::Dialogue, style_b)],
            viewport_w: 1920,
            viewport_h: 1080,
        },
        now + Duration::from_millis(50),
    );
    let shown = engine.slots()[0]
        .content
        .displayed()
        .expect("displayed dialogue");
    let got = shown.style.bg_patch.as_ref().expect("bg_patch present");
    assert_eq!(
        got.left, patch_b.left,
        "stale bg_patch must not survive a Same observation when patch geometry/pixels changed"
    );
    assert_eq!(got.rgb[0], 90);
}

#[test]
fn flat_dark_replacement_is_not_mistaken_for_luma_transform() {
    use waytrans_core::diff::patch_changed_only_by_luma_transform;
    let prev: Vec<u8> = vec![
        85, 88, 90, 92, 95, 97, 99, 102, 104, 106, 109, 111, 113, 116, 118, 120, 85, 88, 90, 94,
        95, 97, 99, 105, 106, 122, 110, 111, 113, 116, 118, 120, 86, 90, 104, 107, 115, 114, 108,
        119, 120, 152, 119, 132, 121, 129, 146, 131, 128, 134, 105, 108, 117, 121, 112, 122, 143,
        135, 151, 139, 123, 127, 145, 138, 112, 104, 108, 137, 110, 110, 112, 117, 117, 158, 120,
        119, 131, 142, 128, 160, 104, 106, 155, 111, 135, 126, 120, 135, 134, 134, 120, 122, 129,
        142, 155, 166, 109, 127, 106, 108, 132, 118, 129, 118, 141, 160, 121, 132, 138, 131, 133,
        149, 112, 123, 105, 108, 124, 111, 124, 117, 127, 132, 121, 133, 137, 128, 133, 145, 107,
        103, 105, 109, 123, 111, 129, 105, 126, 162, 123, 131, 139, 137, 134, 145, 104, 103, 106,
        110, 122, 119, 132, 107, 119, 134, 127, 133, 134, 140, 136, 146, 113, 134, 107, 125, 121,
        130, 126, 142, 137, 134, 140, 143, 141, 144, 144, 148, 95, 113, 103, 120, 111, 114, 106,
        121, 144, 147, 136, 134, 133, 135, 152, 151, 85, 88, 91, 94, 96, 99, 102, 104, 111, 134,
        116, 115, 116, 119, 122, 124, 85, 88, 91, 94, 96, 99, 102, 104, 107, 110, 112, 114, 117,
        119, 121, 124, 85, 88, 91, 94, 96, 99, 102, 104, 107, 110, 112, 115, 117, 119, 122, 124,
        85, 88, 91, 94, 96, 99, 102, 104, 107, 110, 112, 115, 117, 119, 122, 125,
    ];
    let flat_dark: Vec<u8> = vec![
        25, 23, 26, 28, 25, 22, 24, 35, 32, 29, 41, 23, 24, 19, 23, 22, 24, 23, 25, 27, 24, 23, 24,
        35, 33, 29, 41, 28, 24, 21, 25, 24, 25, 24, 24, 25, 25, 24, 25, 34, 33, 28, 46, 26, 23, 24,
        27, 26, 24, 23, 24, 25, 25, 24, 25, 33, 34, 28, 45, 22, 22, 21, 26, 28, 23, 22, 24, 25, 25,
        23, 25, 33, 33, 27, 44, 22, 19, 23, 26, 29, 22, 22, 24, 25, 24, 23, 24, 33, 33, 26, 45, 20,
        23, 23, 26, 36, 21, 22, 24, 25, 24, 23, 23, 32, 33, 25, 45, 20, 26, 24, 30, 37, 21, 22, 24,
        25, 23, 22, 23, 31, 33, 24, 44, 22, 28, 29, 37, 39, 20, 21, 24, 24, 23, 23, 22, 36, 32, 23,
        45, 25, 33, 32, 39, 38, 19, 21, 24, 24, 23, 23, 29, 31, 31, 21, 44, 29, 32, 33, 37, 37, 19,
        22, 24, 23, 23, 24, 29, 28, 30, 22, 44, 30, 29, 34, 39, 38, 19, 21, 24, 23, 22, 23, 23, 28,
        31, 24, 45, 29, 31, 35, 44, 43, 19, 21, 24, 23, 26, 23, 21, 26, 31, 27, 45, 35, 34, 37, 50,
        47, 19, 22, 24, 23, 32, 23, 21, 24, 30, 31, 45, 38, 38, 44, 53, 52, 19, 22, 23, 28, 24, 23,
        19, 25, 30, 33, 43, 44, 48, 57, 57, 61, 19, 21, 25, 28, 22, 21, 21, 26, 31, 34, 41, 46, 60,
        55, 62, 66,
    ];
    assert!(
        !patch_changed_only_by_luma_transform(&prev, &flat_dark),
        "a near-flat dark replacement cannot be explained by a low-gain fit whose residual is almost all of curr variance"
    );

    let dimmed: Vec<u8> = prev.iter().map(|&p| p.saturating_mul(2) / 5 + 4).collect();
    assert!(
        patch_changed_only_by_luma_transform(&prev, &dimmed),
        "genuine dimming transform must still be recognized for P1 protection"
    );
}
