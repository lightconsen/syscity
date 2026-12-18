//! Visual perception layer — OCR and UI element detection from screenshots.
//!
//! This module provides computer-vision-based fallbacks when native
//! accessibility APIs return empty or incomplete results (games, image-based
//! UIs, remote desktops, etc.).
//!
//! Features:
//! - **RapidOCR** (`ocr_rapid`): ONNX-based text detection + recognition
//! - **OmniParser** (`ui_onnx`): ONNX-based UI element detection (buttons,
//!   inputs, checkboxes, icons, etc.)
//!
//! Both are gated behind the `vision` Cargo feature.

pub mod look;
pub use syscity_computer::vision::model_download;
#[cfg(feature = "vision")]
pub use syscity_computer::vision::{ocr_file, ocr_rapid, ui_onnx};
pub mod resolver;
#[cfg(feature = "vision")]
pub use syscity_computer::vision::preprocess;

#[cfg(feature = "vision")]
pub use model_download::{resolve_or_download_vision_models, VisionModelPaths};
#[cfg(feature = "vision")]
pub use preprocess::{
    crop_clamped, decode_screenshot, image_to_nchw_tensor, normalize_image, resize_with_pad,
};
pub use syscity_computer::screen_state::{
    action_changes_geometry, is_screen_mutating_action, off_target_note, pixel_diff, tree_diff,
    DetectedElement, PixelDiffResult, ScreenDiff, ScreenState, TextBlock, TextBlockSer,
    TreeDiffResult,
};

/// Session read-back OCR backend when the `vision` feature is compiled in.
pub fn read_back_ocr_backend() -> Option<std::sync::Arc<dyn crate::computer::ReadBackOcr>> {
    #[cfg(feature = "vision")]
    {
        Some(std::sync::Arc::new(ocr_file::RootReadBackOcr))
    }
    #[cfg(not(feature = "vision"))]
    {
        None
    }
}
