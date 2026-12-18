use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::types::{BackgroundGradient, TextBlockStyle};
use crate::{Result, WaytransError};

pub const MIN_FONT_SCALE: f32 = 0.5;
pub const MAX_FONT_SCALE: f32 = 2.5;
pub const DEFAULT_FONT_SCALE: f32 = 1.0;
pub const DEFAULT_OUTLINE_COLOR: [u8; 4] = [0, 0, 0, 255];
pub const DEFAULT_INPLACE_BG: [u8; 4] = [14, 15, 22, 255];
pub const SELF_CAPTURE_UNDERLAY_ALPHA: u8 = 254;
pub const LIGHT_FG: [u8; 3] = [245, 247, 255];
pub const DARK_FG: [u8; 3] = [18, 20, 28];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContrastMode {
    #[default]
    Auto,
    High,
    Light,
    Dark,
}

/// Shared overlay typography, outline, and contrast configuration passed to Wayland and Windows overlays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayAppearance {
    pub font_family: Option<String>,
    pub font_scale: f32,
    pub outline_color: [u8; 4],
    pub contrast: ContrastMode,
}

impl Default for OverlayAppearance {
    fn default() -> Self {
        Self {
            font_family: None,
            font_scale: DEFAULT_FONT_SCALE,
            outline_color: DEFAULT_OUTLINE_COLOR,
            contrast: ContrastMode::Auto,
        }
    }
}

/// Partial overlay appearance overrides loaded from a config file or CLI flags.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppearanceOverrides {
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub font_scale: Option<f32>,
    #[serde(default)]
    pub outline_color: Option<String>,
    #[serde(default)]
    pub contrast: Option<ContrastMode>,
}

/// Top-level JSON config file (`~/.config/waytrans/config.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WaytransConfigFile {
    #[serde(default)]
    pub appearance: Option<AppearanceOverrides>,
    #[serde(flatten)]
    pub flat: AppearanceOverrides,
}

impl WaytransConfigFile {
    pub fn appearance_overrides(&self) -> AppearanceOverrides {
        let nested = self.appearance.as_ref();
        AppearanceOverrides {
            font_family: nested
                .and_then(|a| a.font_family.clone())
                .or_else(|| self.flat.font_family.clone()),
            font_scale: nested.and_then(|a| a.font_scale).or(self.flat.font_scale),
            outline_color: nested
                .and_then(|a| a.outline_color.clone())
                .or_else(|| self.flat.outline_color.clone()),
            contrast: nested.and_then(|a| a.contrast).or(self.flat.contrast),
        }
    }
}

pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("waytrans")
        .join("config.json")
}

/// Load appearance overrides from `--config <path>` or `~/.config/waytrans/config.json`.
/// Missing default file returns `Ok(None)`; missing explicit path or invalid JSON returns an error.
pub fn load_appearance_config(explicit_path: Option<&Path>) -> Result<Option<AppearanceOverrides>> {
    let (path, required) = match explicit_path {
        Some(p) => (p.to_path_buf(), true),
        None => (default_config_path(), false),
    };
    if !path.exists() {
        if required {
            return Err(WaytransError::Overlay(format!(
                "config file not found: {}",
                path.display()
            )));
        }
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        WaytransError::Overlay(format!("failed reading config {}: {e}", path.display()))
    })?;
    let parsed: WaytransConfigFile = serde_json::from_str(&raw).map_err(|e| {
        WaytransError::Overlay(format!("invalid JSON in config {}: {e}", path.display()))
    })?;
    Ok(Some(parsed.appearance_overrides()))
}

/// Parse `#RRGGBB` or `#RRGGBBAA` (leading `#` optional) into `[r, g, b, a]`.
pub fn parse_hex_color(input: &str) -> Result<[u8; 4]> {
    let hex = input.trim().trim_start_matches('#');
    let parse_byte = |slice: &str| {
        u8::from_str_radix(slice, 16)
            .map_err(|_| WaytransError::Overlay(format!("invalid hex color '{input}'")))
    };
    match hex.len() {
        6 => Ok([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            255,
        ]),
        8 => Ok([
            parse_byte(&hex[0..2])?,
            parse_byte(&hex[2..4])?,
            parse_byte(&hex[4..6])?,
            parse_byte(&hex[6..8])?,
        ]),
        _ => Err(WaytransError::Overlay(format!(
            "invalid hex color '{input}': expected #RRGGBB or #RRGGBBAA"
        ))),
    }
}

fn srgb_channel_luminance(c: u8) -> f32 {
    let v = c as f32 / 255.0;
    if v <= 0.03928 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

pub fn relative_luminance(rgb: [u8; 3]) -> f32 {
    0.2126 * srgb_channel_luminance(rgb[0])
        + 0.7152 * srgb_channel_luminance(rgb[1])
        + 0.0722 * srgb_channel_luminance(rgb[2])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedInplaceStyle {
    pub bg_rgba: [u8; 4],
    pub bg_gradient: Option<BackgroundGradient>,
    pub fg_rgb: [u8; 3],
    pub outline_rgba: Option<[u8; 4]>,
    pub busy_background: bool,
}

fn blend_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let inv = 1.0 - t;
    [
        (a[0] as f32 * inv + b[0] as f32 * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[1] as f32 * inv + b[1] as f32 * t)
            .round()
            .clamp(0.0, 255.0) as u8,
        (a[2] as f32 * inv + b[2] as f32 * t)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

pub fn contrast_ratio(a: [u8; 3], b: [u8; 3]) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

impl OverlayAppearance {
    /// Merge defaults, optional config file overrides, and CLI overrides (CLI > config > defaults).
    pub fn resolve(
        config: Option<&AppearanceOverrides>,
        cli: &AppearanceOverrides,
    ) -> Result<Self> {
        let mut out = Self::default();
        if let Some(cfg) = config {
            out.apply_overrides(cfg)?;
        }
        out.apply_overrides(cli)?;
        Ok(out)
    }

    fn apply_overrides(&mut self, ov: &AppearanceOverrides) -> Result<()> {
        if let Some(ref family) = ov.font_family {
            let trimmed = family.trim();
            if !trimmed.is_empty() {
                self.font_family = Some(trimmed.to_string());
            }
        }
        if let Some(scale) = ov.font_scale {
            if !scale.is_finite() || scale < MIN_FONT_SCALE || scale > MAX_FONT_SCALE {
                return Err(WaytransError::Overlay(format!(
                    "font_scale {scale} out of range ({MIN_FONT_SCALE}..={MAX_FONT_SCALE})"
                )));
            }
            self.font_scale = scale;
        }
        if let Some(ref hex) = ov.outline_color {
            self.outline_color = parse_hex_color(hex)?;
        }
        if let Some(mode) = ov.contrast {
            self.contrast = mode;
        }
        Ok(())
    }

    pub fn scaled_font_px(&self, base_font_size: i32) -> f32 {
        (base_font_size.max(8) as f32 * 1.15 * self.font_scale).clamp(10.0, 96.0)
    }

    /// Select opaque replacement background RGBA and contrasting foreground RGB.
    pub fn resolve_inplace_palette(&self, bg_rgba: Option<[u8; 4]>) -> ([u8; 4], [u8; 3]) {
        let mut bg = bg_rgba.unwrap_or(DEFAULT_INPLACE_BG);
        // Always render in-place replacement patches at 100% opacity so original text never ghosts through.
        bg[3] = 255;
        let bg_rgb = [bg[0], bg[1], bg[2]];
        let light_ratio = contrast_ratio(bg_rgb, LIGHT_FG);
        let dark_ratio = contrast_ratio(bg_rgb, DARK_FG);

        match self.contrast {
            ContrastMode::Auto => {
                let fg = if dark_ratio > light_ratio {
                    DARK_FG
                } else {
                    LIGHT_FG
                };
                (bg, fg)
            }
            ContrastMode::High => {
                // Guarantee WCAG AAA (>= 7.0) by snapping low-contrast midtones to a solid dark/light patch.
                let (best_fg, best_ratio) = if dark_ratio > light_ratio {
                    (DARK_FG, dark_ratio)
                } else {
                    (LIGHT_FG, light_ratio)
                };
                if best_ratio >= 7.0 {
                    (bg, best_fg)
                } else if dark_ratio > light_ratio {
                    ([245, 246, 250, 255], [10, 12, 18])
                } else {
                    ([10, 12, 18, 255], [255, 255, 255])
                }
            }
            ContrastMode::Light => {
                if light_ratio < 4.5 {
                    bg = [14, 15, 22, 255];
                }
                (bg, [255, 255, 255])
            }
            ContrastMode::Dark => {
                if dark_ratio < 4.5 {
                    bg = [242, 244, 248, 255];
                }
                (bg, [16, 18, 24])
            }
        }
    }

    pub fn resolve_inplace_palette_with_underlay(
        &self,
        bg_rgba: Option<[u8; 4]>,
    ) -> ([u8; 4], [u8; 3]) {
        let underlay_alpha = bg_rgba.and_then(|c| {
            if (242..=254).contains(&c[3]) {
                Some(c[3])
            } else {
                None
            }
        });
        let (mut bg, fg) = self.resolve_inplace_palette(bg_rgba);
        if let Some(alpha) = underlay_alpha {
            bg[3] = alpha;
        }
        (bg, fg)
    }

    pub fn resolve_inplace_style(
        &self,
        bg_rgba: Option<[u8; 4]>,
        bg_gradient: Option<BackgroundGradient>,
        text_style: Option<TextBlockStyle>,
    ) -> ResolvedInplaceStyle {
        let underlay_alpha = bg_rgba.and_then(|c| {
            if (242..=254).contains(&c[3]) {
                Some(c[3])
            } else {
                None
            }
        });

        if self.contrast != ContrastMode::Auto {
            let (bg, fg) = self.resolve_inplace_palette_with_underlay(bg_rgba);
            let required = match self.contrast {
                ContrastMode::High => 7.0,
                _ => 4.5,
            };
            let rgb_unchanged = bg_rgba
                .map(|c| [c[0], c[1], c[2]] == [bg[0], bg[1], bg[2]])
                .unwrap_or(false);
            let gradient = if rgb_unchanged {
                bg_gradient.filter(|g| {
                    [g.top_left, g.top_right, g.bottom_left, g.bottom_right]
                        .iter()
                        .all(|&corner| contrast_ratio(corner, fg) >= required)
                })
            } else {
                None
            };
            return ResolvedInplaceStyle {
                bg_rgba: bg,
                bg_gradient: gradient,
                fg_rgb: fg,
                outline_rgba: None,
                busy_background: false,
            };
        }

        let busy = text_style.map(|s| s.busy_background).unwrap_or(false);
        let mut bg = bg_rgba
            .or_else(|| text_style.map(|s| s.bg_rgba))
            .unwrap_or(DEFAULT_INPLACE_BG);
        bg[3] = underlay_alpha.unwrap_or(255);
        let mut gradient = bg_gradient;

        if busy {
            let base_rgb = [bg[0], bg[1], bg[2]];
            let prefers_dark_scrim = match text_style.and_then(|s| s.fg_rgb) {
                Some(fg) => relative_luminance(fg) >= relative_luminance(base_rgb),
                None => relative_luminance(base_rgb) < 0.5,
            };
            let scrim = if prefers_dark_scrim {
                [14, 16, 24]
            } else {
                [242, 240, 236]
            };
            let blended = blend_rgb(base_rgb, scrim, 0.72);
            bg[0] = blended[0];
            bg[1] = blended[1];
            bg[2] = blended[2];
            gradient = None;
        }

        let bg_rgb = [bg[0], bg[1], bg[2]];
        let fg_rgb;
        let mut outline_rgba;

        if let Some(sampled_fg) = text_style.and_then(|s| s.fg_rgb) {
            let cr = contrast_ratio(bg_rgb, sampled_fg);
            let sampled_outline = text_style.and_then(|s| s.outline_rgba);
            if let Some(out) = sampled_outline {
                if contrast_ratio(sampled_fg, [out[0], out[1], out[2]]) >= 6.0 {
                    fg_rgb = sampled_fg;
                    outline_rgba = Some(out);
                } else if cr >= 4.5 {
                    fg_rgb = sampled_fg;
                    outline_rgba = None;
                } else {
                    let target = if relative_luminance(sampled_fg) >= relative_luminance(bg_rgb) {
                        [252, 252, 255]
                    } else {
                        [16, 16, 20]
                    };
                    let mut best_fg = sampled_fg;
                    let mut best_ratio = cr;
                    for step in 1..=12 {
                        let t = step as f32 / 12.0;
                        let cand = blend_rgb(sampled_fg, target, t);
                        let ratio = contrast_ratio(bg_rgb, cand);
                        if ratio > best_ratio {
                            best_ratio = ratio;
                            best_fg = cand;
                        }
                        if ratio >= 4.8 {
                            break;
                        }
                    }
                    if best_ratio < 4.5 {
                        let light_ratio = contrast_ratio(bg_rgb, LIGHT_FG);
                        let dark_ratio = contrast_ratio(bg_rgb, DARK_FG);
                        if light_ratio >= dark_ratio {
                            fg_rgb = LIGHT_FG;
                            outline_rgba = Some([16, 14, 10, 155]);
                        } else {
                            fg_rgb = DARK_FG;
                            outline_rgba = Some([248, 248, 252, 155]);
                        }
                    } else {
                        fg_rgb = best_fg;
                        outline_rgba = None;
                    }
                }
            } else if cr >= 4.5 {
                fg_rgb = sampled_fg;
                outline_rgba = None;
            } else {
                let target = if relative_luminance(sampled_fg) >= relative_luminance(bg_rgb) {
                    [252, 252, 255]
                } else {
                    [16, 16, 20]
                };
                let mut best_fg = sampled_fg;
                let mut best_ratio = cr;
                for step in 1..=12 {
                    let t = step as f32 / 12.0;
                    let cand = blend_rgb(sampled_fg, target, t);
                    let ratio = contrast_ratio(bg_rgb, cand);
                    if ratio > best_ratio {
                        best_ratio = ratio;
                        best_fg = cand;
                    }
                    if ratio >= 4.8 {
                        break;
                    }
                }
                if best_ratio < 4.5 {
                    let light_ratio = contrast_ratio(bg_rgb, LIGHT_FG);
                    let dark_ratio = contrast_ratio(bg_rgb, DARK_FG);
                    if light_ratio >= dark_ratio {
                        fg_rgb = LIGHT_FG;
                        outline_rgba = Some([16, 14, 10, 155]);
                    } else {
                        fg_rgb = DARK_FG;
                        outline_rgba = Some([248, 248, 252, 155]);
                    }
                } else {
                    fg_rgb = best_fg;
                    outline_rgba = None;
                }
            }
        } else {
            let light_ratio = contrast_ratio(bg_rgb, LIGHT_FG);
            let dark_ratio = contrast_ratio(bg_rgb, DARK_FG);
            if dark_ratio > light_ratio {
                fg_rgb = DARK_FG;
                outline_rgba = if dark_ratio < 4.5 {
                    Some([248, 248, 252, 155])
                } else {
                    None
                };
            } else {
                fg_rgb = LIGHT_FG;
                outline_rgba = if light_ratio < 4.5 {
                    Some([16, 14, 10, 155])
                } else {
                    None
                };
            }
        }

        if let Some(g) = gradient {
            if outline_rgba.is_none() {
                let corners = [g.top_left, g.top_right, g.bottom_left, g.bottom_right];
                if corners
                    .iter()
                    .any(|&corner| contrast_ratio(corner, fg_rgb) < 4.0)
                {
                    gradient = None;
                }
            }
        }

        if busy && outline_rgba.is_none() {
            outline_rgba = Some(if relative_luminance(fg_rgb) >= 0.4 {
                [12, 14, 20, 225]
            } else {
                [248, 248, 252, 225]
            });
        }
        ResolvedInplaceStyle {
            bg_rgba: bg,
            bg_gradient: gradient,
            fg_rgb,
            outline_rgba,
            busy_background: busy,
        }
    }

    /// Select foreground RGB and outline RGBA for containerless `Above` subtitles.
    pub fn resolve_above_colors(&self) -> ([u8; 3], [u8; 4]) {
        match self.contrast {
            ContrastMode::Dark => ([18, 20, 28], [248, 250, 255, self.outline_color[3]]),
            ContrastMode::High => (
                [255, 255, 255],
                [
                    self.outline_color[0],
                    self.outline_color[1],
                    self.outline_color[2],
                    255,
                ],
            ),
            ContrastMode::Auto | ContrastMode::Light => ([255, 255, 255], self.outline_color),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn cli_overrides_config_file_which_overrides_defaults() {
        let cfg = AppearanceOverrides {
            font_family: Some("Noto Sans".to_string()),
            font_scale: Some(1.25),
            outline_color: Some("#112233".to_string()),
            contrast: Some(ContrastMode::High),
        };
        let cli = AppearanceOverrides {
            font_family: None,
            font_scale: Some(1.5),
            outline_color: Some("#ff00aa80".to_string()),
            contrast: None,
        };

        let resolved = OverlayAppearance::resolve(Some(&cfg), &cli).unwrap();
        assert_eq!(resolved.font_family.as_deref(), Some("Noto Sans"));
        assert!((resolved.font_scale - 1.5).abs() < 1e-6);
        assert_eq!(resolved.outline_color, [0xff, 0x00, 0xaa, 0x80]);
        assert_eq!(resolved.contrast, ContrastMode::High);
    }

    #[test]
    fn parses_hex_colors_and_rejects_invalid_values() {
        assert_eq!(parse_hex_color("#1a2b3c").unwrap(), [0x1a, 0x2b, 0x3c, 255]);
        assert_eq!(
            parse_hex_color("1a2b3c80").unwrap(),
            [0x1a, 0x2b, 0x3c, 0x80]
        );
        assert!(parse_hex_color("#123").is_err());
        assert!(parse_hex_color("#zzzzzz").is_err());
    }

    #[test]
    fn rejects_out_of_range_font_scale() {
        let cli = AppearanceOverrides {
            font_scale: Some(0.1),
            ..Default::default()
        };
        assert!(OverlayAppearance::resolve(None, &cli).is_err());
    }

    #[test]
    fn selects_high_contrast_text_on_dark_light_and_midtone_scenes() {
        let auto = OverlayAppearance::default();
        let (dark_bg, dark_scene_fg) = auto.resolve_inplace_palette(Some([16, 18, 28, 200]));
        assert_eq!(dark_bg[3], 255);
        assert_eq!(dark_scene_fg, LIGHT_FG);
        let (light_bg, light_scene_fg) = auto.resolve_inplace_palette(Some([238, 240, 245, 200]));
        assert_eq!(light_bg[3], 255);
        assert_eq!(light_scene_fg, DARK_FG);

        let high = OverlayAppearance {
            contrast: ContrastMode::High,
            ..Default::default()
        };
        let (mid_bg, mid_fg) = high.resolve_inplace_palette(Some([120, 120, 120, 200]));
        assert_eq!(mid_bg[3], 255);
        assert!(
            contrast_ratio([mid_bg[0], mid_bg[1], mid_bg[2]], mid_fg) >= 7.0,
            "high contrast mode must achieve >= 7.0 contrast ratio"
        );
    }

    #[test]
    fn underlay_palette_helper_preserves_translucent_alpha_without_weakening_legacy_palette() {
        let app = OverlayAppearance::default();
        let (legacy_bg, _) =
            app.resolve_inplace_palette(Some([16, 18, 28, SELF_CAPTURE_UNDERLAY_ALPHA]));
        assert_eq!(legacy_bg[3], 255);
        for alpha in 242..=250 {
            let (bg, fg) = app.resolve_inplace_palette_with_underlay(Some([16, 18, 28, alpha]));
            assert_eq!(bg[3], alpha);
            assert_eq!(fg, LIGHT_FG);
        }
        let (opaque_bg, _) = app.resolve_inplace_palette_with_underlay(Some([16, 18, 28, 240]));
        assert_eq!(opaque_bg[3], 255);
        let (fallback_bg, _) = app.resolve_inplace_palette_with_underlay(None);
        assert_eq!(fallback_bg[3], 255);
    }

    #[test]
    fn resolves_sampled_pill_and_busy_scene_styles_without_losing_surface_metadata() {
        let appearance = OverlayAppearance::default();
        let white_surface = crate::types::TextBlockStyle {
            bg_rgba: [255, 255, 255, 255],
            bg_gradient: None,
            fg_rgb: Some([92, 54, 34]),
            outline_rgba: None,
            surface_rect: Some(crate::Rect::from_xywh(20, 30, 280, 48)),
            ink_rect: None,
            centered_in_surface: true,
            busy_background: false,
        };
        let white = appearance.resolve_inplace_style(
            Some(white_surface.bg_rgba),
            None,
            Some(white_surface),
        );
        assert_eq!(white.bg_rgba, [255, 255, 255, 255]);
        assert_eq!(white.bg_gradient, None);
        assert_eq!(white.fg_rgb, [92, 54, 34]);
        assert_eq!(
            white_surface.surface_rect,
            Some(crate::Rect::from_xywh(20, 30, 280, 48))
        );

        let busy_scene = crate::types::TextBlockStyle {
            bg_rgba: [88, 108, 138, 255],
            bg_gradient: None,
            fg_rgb: Some([250, 250, 250]),
            outline_rgba: None,
            surface_rect: None,
            ink_rect: None,
            centered_in_surface: false,
            busy_background: true,
        };
        let busy = appearance.resolve_inplace_style(
            Some(busy_scene.bg_rgba),
            Some(crate::types::BackgroundGradient {
                top_left: [70, 90, 120],
                top_right: [100, 120, 150],
                bottom_left: [70, 90, 120],
                bottom_right: [100, 120, 150],
            }),
            Some(busy_scene),
        );
        assert!(busy.busy_background);
        assert_eq!(busy.bg_gradient, None);
    }

    #[test]
    fn loads_json_config_file_with_nested_or_flat_fields() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("waytrans_cfg_{uniq}.json"));
        fs::write(
            &path,
            r##"{"appearance":{"font_family":"Inter","font_scale":1.2,"outline_color":"#001122","contrast":"high"}}"##,
        )
        .unwrap();

        let loaded = load_appearance_config(Some(&path)).unwrap().unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(loaded.font_family.as_deref(), Some("Inter"));
        assert_eq!(loaded.font_scale, Some(1.2));
        assert_eq!(loaded.outline_color.as_deref(), Some("#001122"));
        assert_eq!(loaded.contrast, Some(ContrastMode::High));
    }
}
