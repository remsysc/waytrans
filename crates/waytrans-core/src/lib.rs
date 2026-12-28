pub mod appearance;
pub mod context;
pub mod diff;
pub mod engine;
pub mod identity;
pub mod layout;
pub mod ocr;
pub mod preprocess;
pub mod runtime;
pub mod scene;
pub mod settle;
pub mod text_pipe;
pub mod trace;
pub mod translator;
pub mod types;
pub mod vn_layout;

pub use appearance::{
    load_appearance_config, parse_hex_color, AppearanceOverrides, ContrastMode, OverlayAppearance,
    ResolvedInplaceStyle,
};
pub use types::*;
