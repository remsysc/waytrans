pub mod appearance;
pub mod diff;
pub mod layout;
pub mod live;
pub mod ocr;
pub mod preprocess;
pub mod tracking;
pub mod translator;
pub mod types;

pub use appearance::{
    load_appearance_config, parse_hex_color, AppearanceOverrides, ContrastMode, OverlayAppearance,
    ResolvedInplaceStyle,
};
pub use types::*;
