//! Visual perception helpers shared by the vision feature.

pub mod model_download;
#[cfg(feature = "vision")]
pub mod ocr_file;
#[cfg(feature = "vision")]
pub mod ocr_rapid;
#[cfg(feature = "vision")]
pub mod preprocess;
#[cfg(feature = "vision")]
pub mod ui_onnx;

pub use crate::screen_state::{DetectedElement, TextBlock};
pub use crate::types::Rect;
#[cfg(feature = "vision")]
pub use model_download::{resolve_or_download_vision_models, VisionModelPaths};

#[cfg(feature = "vision")]
pub use preprocess::{
    crop_clamped, decode_screenshot, image_to_nchw_tensor, normalize_image, resize_with_pad,
};

/// The process-wide ONNX Runtime environment.
///
/// `ort` allows only one environment per process, so both vision backends share
/// this one. Private on purpose: sessions must be built through [`cpu_session`]
/// so the execution-provider policy is pinned to the CPU.
#[cfg(feature = "vision")]
fn ort_environment() -> crate::Result<&'static ort::environment::Environment> {
    use std::sync::OnceLock;

    use crate::ComputerError;

    static ENV: OnceLock<ort::environment::Environment> = OnceLock::new();

    if ENV.get().is_none() {
        let env = ort::init()
            .build()
            .map_err(|e| ComputerError::Other(format!("ORT environment error: {}", e)))?;
        // Err means another thread initialized the environment first; that
        // one is the process-wide environment either way.
        let _ = ENV.set(env);
    }

    ENV.get()
        .ok_or_else(|| ComputerError::Other("ORT environment not initialized".to_string()))
}

/// Load an ONNX model into a session pinned to the CPU execution provider.
///
/// `Session::builder` sets the EP selection policy to `MaxEfficiency`, which
/// on macOS registers CoreML and miscomputes these models; only
/// `AutoDevicePolicy::PreferCPU` registers nothing and reads them correctly.
#[cfg(feature = "vision")]
pub(crate) fn cpu_session(path: &str) -> crate::Result<ort::session::Session> {
    use crate::ComputerError;

    let builder = ort::session::Session::builder(ort_environment()?)
        .map_err(|e| ComputerError::Other(format!("ORT builder error: {}", e)))?;
    let mut builder = builder
        .with_auto_device(ort::session::builder::AutoDevicePolicy::PreferCPU)
        .map_err(|e| ComputerError::Other(format!("ORT execution provider error: {}", e)))?;
    builder
        .commit_from_file(path)
        .map_err(|e| ComputerError::Other(format!("Failed to load ONNX model {path}: {}", e)))
}
