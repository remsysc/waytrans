pub mod appearance;
pub mod context;
pub mod diff;
pub mod layout;
pub mod live;
pub mod ocr;
pub mod preprocess;
pub mod settle;
pub mod text_pipe;
pub mod tracking;
pub mod translator;
pub mod types;
pub mod vn_layout;

pub use appearance::{
    load_appearance_config, parse_hex_color, AppearanceOverrides, ContrastMode, OverlayAppearance,
    ResolvedInplaceStyle,
};
pub use types::*;
