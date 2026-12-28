#![cfg(target_os = "linux")]

use std::time::Duration;

use waytrans_core::{
    CaptureTrust, Frame, MaskMode, OverlayAppearance, OverlayItem, OverlayPresenter,
    PlacedOverlayBlock, Rect, RenderPlan, ScreenCapture,
};
use waytrans_wayland::{
    get_active_monitor_geometry, list_ext_toplevels, CaptureOpenOptions, ExtToplevelCapture,
    WaylandLayerOverlay,
};

fn count_magenta_pixels(frame: &Frame) -> usize {
    frame
        .rgb
        .chunks_exact(3)
        .filter(|px| px[0] >= 245 && px[1] <= 10 && px[2] >= 245)
        .count()
}

#[test]
#[ignore]
fn ext_copy_excludes_magenta_layer_overlay_across_100_frames() {
    let toplevels = list_ext_toplevels().expect("list_ext_toplevels should succeed on Hyprland");
    assert!(!toplevels.is_empty(), "expected at least one live toplevel");

    let requested = std::env::var("WAYTRANS_LIVE_TEST_WINDOW").ok();
    let chosen = requested
        .as_deref()
        .and_then(|sel| {
            toplevels.iter().find(|t| {
                t.identifier == sel
                    || t.app_id.eq_ignore_ascii_case(sel)
                    || t.title.to_ascii_lowercase().contains(&sel.to_ascii_lowercase())
            })
        })
        .or_else(|| {
            toplevels.iter().find(|t| {
                t.geometry
                    .map(|(_, _, w, h)| w >= 200 && h >= 200)
                    .unwrap_or(false)
                    && (t.app_id.eq_ignore_ascii_case("kitty")
                        || t.app_id.eq_ignore_ascii_case("spotify"))
            })
        })
        .or_else(|| {
            toplevels.iter().find(|t| {
                t.geometry
                    .map(|(_, _, w, h)| w >= 200 && h >= 200)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(&toplevels[0]);

    let fallback_mon = get_active_monitor_geometry();
    let options = CaptureOpenOptions::default().with_window(chosen.identifier.clone());
    let mut capture =
        ExtToplevelCapture::open(&options, fallback_mon).expect("ExtToplevelCapture should open");
    assert_eq!(capture.capture_trust(), CaptureTrust::Isolated);

    let baseline = capture.capture().expect("baseline ext-copy frame");
    assert!(baseline.width > 0 && baseline.height > 0);
    let baseline_magenta = count_magenta_pixels(&baseline);

    let (scan_x, scan_y, scan_w, scan_h) = capture.scan_geometry();
    let (mon_x, mon_y, mon_w, mon_h) = capture.monitor_geometry();
    let scan_offset = (scan_x - mon_x, scan_y - mon_y);
    let monitor_name = capture.monitor_name();

    let mut overlay = WaylandLayerOverlay::new_for_output(
        mon_w,
        mon_h,
        monitor_name.as_deref(),
        OverlayAppearance::default(),
    )
    .expect("WaylandLayerOverlay should open");

    let box_w = (scan_w as i32 / 2).clamp(120, 480);
    let box_h = (scan_h as i32 / 4).clamp(80, 240);
    let box_x = ((scan_w as i32 - box_w) / 2).max(0);
    let box_y = ((scan_h as i32 - box_h) / 2).max(0);
    let src_rect = Rect::from_xywh(box_x, box_y, box_w, box_h);

    let mut max_magenta_delta = 0usize;
    let mut captured_frames = 0usize;
    for i in 0..100usize {
        if i % 10 == 0 {
            let show_magenta = (i / 10) % 2 == 0;
            if show_magenta {
                let probe_label = format!("MAGENTA PROBE {}", i / 20 + 1);
                let items = vec![OverlayItem::from_placed_block(
                    PlacedOverlayBlock {
                        bg_patch: None,
                        pos_x: scan_offset.0 + box_x,
                        pos_y: scan_offset.1 + box_y,
                        font_size: 28,
                        max_width: box_w,
                        est_height: box_h,
                        trans: &probe_label,
                        src_rect,
                        bg_rgba: Some([255, 0, 255, 255]),
                        bg_gradient: None,
                        text_style: None,
                        mask_mode: MaskMode::OpaqueFill,
                    },
                    scan_offset,
                )];
                overlay
                    .present(RenderPlan::visible(1, items, Vec::new(), scan_offset, Vec::new()))
                    .expect("overlay update magenta");
            } else {
                overlay
                    .present(RenderPlan::visible(1, Vec::new(), Vec::new(), scan_offset, Vec::new()))
                    .expect("overlay clear");
            }
        }
        std::thread::sleep(Duration::from_millis(10));
        let frame = capture.capture().expect("ext-copy frame during magenta flash");
        let magenta = count_magenta_pixels(&frame);
        let delta = magenta.saturating_sub(baseline_magenta);
        if delta > max_magenta_delta {
            max_magenta_delta = delta;
        }
        captured_frames += 1;
    }

    let mut waited_ms = 0usize;
    while overlay.commit_count() < 10 && waited_ms < 2000 {
        std::thread::sleep(Duration::from_millis(10));
        waited_ms += 10;
    }
    let commit_count = overlay.commit_count();
    let committed_slots = overlay.committed_slots();
    overlay.shutdown();
    println!(
        "ext_copy_live_gate: window={} ({}) size={}x{} baseline_magenta={} frames={} max_magenta_delta={} commits={} slots={:?}",
        chosen.identifier,
        chosen.app_id,
        baseline.width,
        baseline.height,
        baseline_magenta,
        captured_frames,
        max_magenta_delta,
        commit_count,
        committed_slots
    );
    assert_eq!(captured_frames, 100);
    assert_eq!(
        commit_count, 10,
        "expected all 10 overlay presents to commit, slots={:?}",
        committed_slots
    );
    assert_eq!(committed_slots.len(), 10);
    assert!(
        committed_slots.iter().all(|&slot| slot < 2),
        "invalid buffer slot in {:?}",
        committed_slots
    );
    assert!(
        committed_slots.contains(&0) && committed_slots.contains(&1),
        "both buffer slots should be used, got {:?}",
        committed_slots
    );
    assert!(
        committed_slots.windows(2).all(|pair| pair[0] != pair[1]),
        "buffer slots should alternate, got {:?}",
        committed_slots
    );
    assert_eq!(
        max_magenta_delta, 0,
        "ext-copy captured overlay magenta pixels!"
    );
}
