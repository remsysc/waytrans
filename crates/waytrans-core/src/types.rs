use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum WaytransError {
    #[error("capture error: {0}")]
    Capture(String),
    #[error("ocr error: {0}")]
    Ocr(String),
    #[error("translation error: {0}")]
    Translation(String),
    #[error("overlay error: {0}")]
    Overlay(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, WaytransError>;

/// Captured RGB24 frame in logical scan coordinates.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Packed RGB24 bytes (`width * height * 3`).
    pub rgb: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32, rgb: Vec<u8>) -> Self {
        Self { width, height, rgb }
    }
}

/// Axis-aligned rectangle in pixels (x, y, right, bottom).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn from_xywh(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self {
            left: x,
            top: y,
            right: x + w.max(1),
            bottom: y + h.max(1),
        }
    }

    pub fn width(&self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(1)
    }

    pub fn area(&self) -> i64 {
        (self.width() as i64) * (self.height() as i64)
    }

    pub fn translated(self, dx: i32, dy: i32) -> Self {
        Self {
            left: self.left + dx,
            top: self.top + dy,
            right: self.right + dx,
            bottom: self.bottom + dy,
        }
    }
}

/// Return true if two bounding boxes overlap (with optional padding margin).
pub fn boxes_overlap(a: Rect, b: Rect, margin: i32) -> bool {
    !(a.right + margin < b.left
        || b.right + margin < a.left
        || a.bottom + margin < b.top
        || b.bottom + margin < a.top)
}

/// Return true if intersection covers at least `min_fraction` of the smaller box.
pub fn significant_overlap(a: Rect, b: Rect, min_fraction: f64) -> bool {
    let iw = a.right.min(b.right) - a.left.max(b.left);
    let ih = a.bottom.min(b.bottom) - a.top.max(b.top);
    if iw <= 0 || ih <= 0 {
        return false;
    }
    let smaller = a.area().min(b.area());
    smaller > 0 && ((iw as f64) * (ih as f64)) / (smaller as f64) >= min_fraction
}

/// Single OCR line with bounding box in scan-logical coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub conf: f32,
}

impl OcrLine {
    pub fn right(&self) -> i32 {
        self.left + self.width
    }

    pub fn bottom(&self) -> i32 {
        self.top + self.height
    }
}

/// Unified dialogue or menu block formed by clustering OCR lines.
#[derive(Debug, Clone, PartialEq)]
pub struct DialogueBlock {
    pub lines: Vec<OcrLine>,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub combined_text: String,
    pub avg_line_height: i32,
}

impl DialogueBlock {
    pub fn rect(&self) -> Rect {
        Rect {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }

    pub fn width(&self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MaskMode {
    #[default]
    InkPatch,
    OpaqueFill,
    Ignore,
}

impl MaskMode {
    pub fn from_role(role: &str) -> Self {
        match role {
            "choice" => Self::OpaqueFill,
            "hud" => Self::Ignore,
            _ => Self::InkPatch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    Google,
    OpenAi,
    Gemini,
}

impl Engine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Engine::Google => "google",
            Engine::OpenAi => "openai",
            Engine::Gemini => "gemini",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundGradient {
    pub top_left: [u8; 3],
    pub top_right: [u8; 3],
    pub bottom_left: [u8; 3],
    pub bottom_right: [u8; 3],
}

impl BackgroundGradient {
    pub fn solid(rgb: [u8; 3]) -> Self {
        Self {
            top_left: rgb,
            top_right: rgb,
            bottom_left: rgb,
            bottom_right: rgb,
        }
    }

    pub fn sample(&self, u: f32, v: f32) -> [u8; 3] {
        let u = u.clamp(0.0, 1.0);
        let v = v.clamp(0.0, 1.0);
        let lerp = |a: [u8; 3], b: [u8; 3], t: f32| -> [u8; 3] {
            let inv = 1.0 - t;
            [
                (a[0] as f32 * inv + b[0] as f32 * t).round() as u8,
                (a[1] as f32 * inv + b[1] as f32 * t).round() as u8,
                (a[2] as f32 * inv + b[2] as f32 * t).round() as u8,
            ]
        };
        let top = lerp(self.top_left, self.top_right, u);
        let bottom = lerp(self.bottom_left, self.bottom_right, u);
        lerp(top, bottom, v)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextBlockStyle {
    pub bg_rgba: [u8; 4],
    pub bg_gradient: Option<BackgroundGradient>,
    pub fg_rgb: Option<[u8; 3]>,
    pub outline_rgba: Option<[u8; 4]>,
    pub surface_rect: Option<Rect>,
    #[serde(default)]
    pub ink_rect: Option<Rect>,
    pub centered_in_surface: bool,
    pub busy_background: bool,
}

impl TextBlockStyle {
    pub fn is_tight_pill_surface(surf: Rect, ref_h: i32) -> bool {
        surf.height() <= (ref_h as f32 * 3.0) as i32 && surf.height() >= 20
    }

    pub fn translated(mut self, dx: i32, dy: i32) -> Self {
        if let Some(ref mut surf) = self.surface_rect {
            *surf = surf.translated(dx, dy);
        }
        if let Some(ref mut ink) = self.ink_rect {
            *ink = ink.translated(dx, dy);
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundPatch {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub mask: Vec<u8>,
}

impl BackgroundPatch {
    pub fn rect(&self) -> Rect {
        Rect::from_xywh(self.left, self.top, self.width as i32, self.height as i32)
    }
    pub fn translated(&self, dx: i32, dy: i32) -> Self {
        let mut p = self.clone();
        p.left += dx;
        p.top += dy;
        p
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverlayItem {
    pub bg_patch: Option<std::sync::Arc<BackgroundPatch>>,
    pub pos_x: i32,
    pub pos_y: i32,
    pub font_size: i32,
    pub max_width: i32,
    pub est_height: i32,
    pub actual_w: i32,
    pub trans: String,
    pub src_left_mon: i32,
    pub src_w: i32,
    pub src_top_mon: i32,
    pub src_bottom_mon: i32,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
    pub mask_mode: MaskMode,
    pub is_speaker: bool,
}

pub struct PlacedOverlayBlock<'a> {
    pub bg_patch: Option<std::sync::Arc<BackgroundPatch>>,
    pub pos_x: i32,
    pub pos_y: i32,
    pub font_size: i32,
    pub max_width: i32,
    pub est_height: i32,
    pub trans: &'a str,
    pub src_rect: Rect,
    pub bg_rgba: Option<[u8; 4]>,
    pub bg_gradient: Option<BackgroundGradient>,
    pub text_style: Option<TextBlockStyle>,
    pub mask_mode: MaskMode,
}

impl OverlayItem {
    pub fn from_placed_block(block: PlacedOverlayBlock<'_>, scan_offset: (i32, i32)) -> Self {
        let (dx, dy) = scan_offset;
        Self {
            bg_patch: block
                .bg_patch
                .map(|p| std::sync::Arc::new(p.translated(dx, dy))),
            pos_x: block.pos_x,
            pos_y: block.pos_y,
            font_size: block.font_size,
            max_width: block.max_width,
            est_height: block.est_height,
            actual_w: block.max_width,
            trans: block.trans.to_string(),
            src_left_mon: dx + block.src_rect.left,
            src_w: block.src_rect.width(),
            src_top_mon: dy + block.src_rect.top,
            src_bottom_mon: dy + block.src_rect.bottom,
            bg_rgba: block.bg_rgba,
            bg_gradient: block.bg_gradient,
            text_style: block.text_style.map(|st| st.translated(dx, dy)),
            mask_mode: block.mask_mode,
            is_speaker: false,
        }
    }
}

/// Structured rolling turn for context-aware LLM translation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DialogueTurn {
    pub speaker: String,
    pub source: String,
    pub translation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OcclusionMode {
    #[default]
    Clip,
    Hide,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureTrust {
    Isolated,
    CompositedIncludesOverlay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    Resized { width: u32, height: u32 },
    Lost(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegionSpec {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RegionSpec {
    pub fn full() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 1.0,
            bottom: 1.0,
        }
    }

    pub fn bottom_fraction(fraction: f32) -> Self {
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.05, 1.0)
        } else {
            1.0
        };
        Self {
            left: 0.0,
            top: 1.0 - fraction,
            right: 1.0,
            bottom: 1.0,
        }
    }

    pub fn from_window_subrect(
        window_rect: (i32, i32, u32, u32),
        region_rect: (i32, i32, u32, u32),
    ) -> Option<Self> {
        let (wx, wy, ww, wh) = window_rect;
        let (rx, ry, rw, rh) = region_rect;
        if ww == 0 || wh == 0 || rw == 0 || rh == 0 {
            return None;
        }
        let ww_f = ww as f64;
        let wh_f = wh as f64;
        let left = ((rx - wx) as f64 / ww_f).clamp(0.0, 1.0) as f32;
        let top = ((ry - wy) as f64 / wh_f).clamp(0.0, 1.0) as f32;
        let right = ((rx as i64 + rw as i64 - wx as i64) as f64 / ww_f).clamp(0.0, 1.0) as f32;
        let bottom = ((ry as i64 + rh as i64 - wy as i64) as f64 / wh_f).clamp(0.0, 1.0) as f32;
        if right <= left || bottom <= top {
            return None;
        }
        Some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub fn to_pixel_crop(&self, frame_w: u32, frame_h: u32) -> (u32, u32, u32, u32) {
        let fw = frame_w.max(1);
        let fh = frame_h.max(1);
        let x0 = ((self.left.clamp(0.0, 1.0) * fw as f32).floor() as u32).min(fw - 1);
        let y0 = ((self.top.clamp(0.0, 1.0) * fh as f32).floor() as u32).min(fh - 1);
        let x1 = ((self.right.clamp(0.0, 1.0) * fw as f32).ceil() as u32).clamp(x0 + 1, fw);
        let y1 = ((self.bottom.clamp(0.0, 1.0) * fh as f32).ceil() as u32).clamp(y0 + 1, fh);
        (x0, y0, x1 - x0, y1 - y0)
    }

    pub fn to_logical_rect(&self, win_x: i32, win_y: i32, win_w: u32, win_h: u32) -> (i32, i32, u32, u32) {
        let (px, py, pw, ph) = self.to_pixel_crop(win_w, win_h);
        (
            win_x.saturating_add(px as i32),
            win_y.saturating_add(py as i32),
            pw,
            ph,
        )
    }

    pub fn is_full(&self) -> bool {
        const EPS: f32 = 1e-4;
        self.left <= EPS && self.top <= EPS && self.right >= 1.0 - EPS && self.bottom >= 1.0 - EPS
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMapping {
    pub buffer_width: u32,
    pub buffer_height: u32,
    pub window_x: i32,
    pub window_y: i32,
    pub window_width: u32,
    pub window_height: u32,
    pub region: RegionSpec,
}

impl FrameMapping {
    pub fn buffer_crop_rect(&self) -> (u32, u32, u32, u32) {
        self.region.to_pixel_crop(self.buffer_width, self.buffer_height)
    }

    pub fn logical_scan_rect(&self) -> (i32, i32, u32, u32) {
        self.region
            .to_logical_rect(self.window_x, self.window_y, self.window_width, self.window_height)
    }

    pub fn buffer_to_logical_point(&self, bx: f32, by: f32) -> (f32, f32) {
        let sx = if self.buffer_width == 0 {
            0.0
        } else {
            self.window_width as f32 / self.buffer_width as f32
        };
        let sy = if self.buffer_height == 0 {
            0.0
        } else {
            self.window_height as f32 / self.buffer_height as f32
        };
        (
            self.window_x as f32 + bx * sx,
            self.window_y as f32 + by * sy,
        )
    }
}

/// Cross-platform screen capture backend.
pub trait ScreenCapture: Send {
    fn capture(&mut self) -> Result<Frame>;
    fn capture_fresh(&mut self, _timeout: std::time::Duration) -> Result<Frame> {
        self.capture()
    }
    fn scan_geometry(&self) -> (i32, i32, u32, u32);
    fn monitor_geometry(&self) -> (i32, i32, u32, u32);
    fn capture_trust(&self) -> CaptureTrust {
        CaptureTrust::Isolated
    }
    fn occluding_rects(&self) -> Vec<Rect> {
        Vec::new()
    }
    fn target_window_focused(&self) -> bool {
        true
    }
    fn drain_capture_events(&mut self) -> Vec<CaptureEvent> {
        Vec::new()
    }
    fn frame_sequence(&self) -> Option<u64> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderPlan {
    pub epoch: u64,
    pub visible: bool,
    pub items: Vec<OverlayItem>,
    pub source_obstacles: Vec<Rect>,
    pub scan_offset: (i32, i32),
    pub occluding_rects: Vec<Rect>,
}

impl RenderPlan {
    pub fn hidden(epoch: u64, scan_offset: (i32, i32), occluding_rects: Vec<Rect>) -> Self {
        Self {
            epoch,
            visible: false,
            items: Vec::new(),
            source_obstacles: Vec::new(),
            scan_offset,
            occluding_rects,
        }
    }

    pub fn visible(
        epoch: u64,
        items: Vec<OverlayItem>,
        source_obstacles: Vec<Rect>,
        scan_offset: (i32, i32),
        occluding_rects: Vec<Rect>,
    ) -> Self {
        Self {
            epoch,
            visible: true,
            items,
            source_obstacles,
            scan_offset,
            occluding_rects,
        }
    }
}

pub trait OverlayPresenter: Send {
    fn present(&mut self, plan: RenderPlan) -> Result<Vec<Rect>>;
    fn shutdown(&mut self) {}
}

/// Cross-platform OCR backend operating on raw RGB frames and optional mask rectangles.
pub trait OcrEngine: Send + Sync {
    fn read_lines(
        &self,
        frame: &Frame,
        mask_rects: &[Rect],
        lang: &str,
        psm: i32,
        min_confidence: f32,
        min_line_confidence: f32,
    ) -> Result<Vec<OcrLine>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_placed_block_translates_surface_ink_patch_and_sets_actual_w() {
        let patch = BackgroundPatch {
            left: 10,
            top: 20,
            width: 30,
            height: 40,
            rgb: vec![0; 30 * 40 * 3],
            mask: vec![255; 30 * 40],
        };
        let style = TextBlockStyle {
            bg_rgba: [10, 20, 30, 200],
            bg_gradient: None,
            fg_rgb: Some([255, 255, 255]),
            outline_rgba: None,
            surface_rect: Some(Rect::from_xywh(5, 10, 100, 50)),
            ink_rect: Some(Rect::from_xywh(12, 18, 80, 28)),
            centered_in_surface: false,
            busy_background: false,
        };
        let item = OverlayItem::from_placed_block(
            PlacedOverlayBlock {
                bg_patch: Some(std::sync::Arc::new(patch)),
                pos_x: 112,
                pos_y: 218,
                font_size: 18,
                max_width: 140,
                est_height: 36,
                trans: "Hello",
                src_rect: Rect::from_xywh(12, 18, 80, 28),
                bg_rgba: Some([10, 20, 30, 200]),
                bg_gradient: None,
                text_style: Some(style),
                mask_mode: MaskMode::InkPatch,
            },
            (100, 200),
        );

        assert_eq!(item.actual_w, 140);
        assert_eq!(item.max_width, 140);
        assert_eq!(item.src_left_mon, 112);
        assert_eq!(item.src_top_mon, 218);
        assert_eq!(item.src_bottom_mon, 246);
        assert_eq!(item.src_w, 80);
        let st = item.text_style.unwrap();
        assert_eq!(st.surface_rect, Some(Rect::from_xywh(105, 210, 100, 50)));
        assert_eq!(st.ink_rect, Some(Rect::from_xywh(112, 218, 80, 28)));
        let translated_patch = item.bg_patch.unwrap();
        assert_eq!(translated_patch.left, 110);
        assert_eq!(translated_patch.top, 220);
    }

    #[test]
    fn region_spec_clamps_and_builds_bottom_zone() {
        let full = RegionSpec::full();
        assert!(full.is_full());
        assert_eq!(full.to_pixel_crop(1920, 1080), (0, 0, 1920, 1080));
        assert_eq!(full.to_logical_rect(100, 50, 800, 600), (100, 50, 800, 600));

        let bottom = RegionSpec::bottom_fraction(0.35);
        assert!((bottom.top - 0.65).abs() < 1e-5);
        assert_eq!(bottom.bottom, 1.0);
        assert!(!bottom.is_full());
        assert_eq!(bottom.to_pixel_crop(1000, 1000), (0, 650, 1000, 350));
        assert_eq!(bottom.to_logical_rect(10, 20, 1000, 1000), (10, 670, 1000, 350));

        let clamped_low = RegionSpec::bottom_fraction(0.001);
        assert!((clamped_low.top - 0.95).abs() < 1e-5);
        let clamped_high = RegionSpec::bottom_fraction(4.0);
        assert!(clamped_high.is_full());
        let clamped_tiny = RegionSpec {
            left: -1.0,
            top: 2.0,
            right: -2.0,
            bottom: -3.0,
        };
        assert_eq!(clamped_tiny.to_pixel_crop(100, 50), (0, 49, 1, 1));
    }

    #[test]
    fn region_spec_converts_window_subrect() {
        let spec = RegionSpec::from_window_subrect((100, 200, 800, 600), (300, 500, 200, 150))
            .expect("overlapping subrect should normalize");
        assert!((spec.left - 0.25).abs() < 1e-5);
        assert!((spec.top - 0.5).abs() < 1e-5);
        assert!((spec.right - 0.5).abs() < 1e-5);
        assert!((spec.bottom - 0.75).abs() < 1e-5);

        let clipped = RegionSpec::from_window_subrect((0, 0, 100, 100), (-50, 50, 100, 100))
            .expect("partially overlapping rect clamps to window");
        assert_eq!(clipped.left, 0.0);
        assert!((clipped.right - 0.5).abs() < 1e-5);
        assert!((clipped.top - 0.5).abs() < 1e-5);
        assert_eq!(clipped.bottom, 1.0);

        assert!(RegionSpec::from_window_subrect((0, 0, 100, 100), (200, 200, 10, 10)).is_none());
        assert!(RegionSpec::from_window_subrect((0, 0, 0, 100), (0, 0, 10, 10)).is_none());
        assert!(RegionSpec::from_window_subrect((0, 0, 100, 100), (0, 0, 0, 10)).is_none());
    }

    #[test]
    fn frame_mapping_handles_hidpi_coordinates_and_crop() {
        let mapping = FrameMapping {
            buffer_width: 2700,
            buffer_height: 1600,
            window_x: 100,
            window_y: 50,
            window_width: 1350,
            window_height: 800,
            region: RegionSpec::bottom_fraction(0.35),
        };
        assert_eq!(mapping.buffer_crop_rect(), (0, 1040, 2700, 560));
        assert_eq!(mapping.logical_scan_rect(), (100, 570, 1350, 280));
        let (lx, ly) = mapping.buffer_to_logical_point(200.0, 400.0);
        assert!((lx - 200.0).abs() < 0.01);
        assert!((ly - 250.0).abs() < 0.01);
        let degenerate = FrameMapping {
            buffer_width: 0,
            buffer_height: 0,
            ..mapping
        };
        assert_eq!(degenerate.buffer_to_logical_point(10.0, 20.0), (100.0, 50.0));
    }
}
