//! Text-read-back seam for the driver crate.
//!
//! The session decides *where* to read a field back; the OCR engine itself is
//! supplied by the embedding application through [`ReadBackOcr`], so the driver
//! crate does not depend on the heavy ONNX runtime.

use crate::types::{Rect, Screenshot};

/// Recognized text, one detected block per line, in reading order.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrText {
    /// Recognized text, one detected block per line, in reading order.
    pub text: String,
    /// Mean per-block confidence (`0.0` when nothing was detected).
    pub mean_confidence: f32,
    /// Number of text blocks that went into `text`.
    pub blocks: usize,
}

impl OcrText {
    /// Whether the recognition is solid enough to rely on. Below this the
    /// text is often fragments of the right characters in the wrong order —
    /// useful as a hint, dangerous as evidence.
    pub fn is_reliable(&self) -> bool {
        self.mean_confidence >= 0.75
    }

    /// The reading of an image whose detector found no text at all.
    #[doc(hidden)]
    pub fn nothing_found() -> Self {
        Self {
            text: String::new(),
            mean_confidence: 0.0,
            blocks: 0,
        }
    }
}

/// The OCR backend used by session read-back.
#[async_trait::async_trait]
pub trait ReadBackOcr: Send + Sync + std::fmt::Debug {
    /// Config spelling of the active recognition preset, for log messages.
    fn preset_key(&self) -> &'static str;

    /// Whether the preset's model files are installed under `model_dir`.
    fn models_installed(&self, model_dir: &str) -> bool;

    /// Read the text in `shot` (optionally cropped to `crop`).
    async fn read(
        &self,
        shot: &Screenshot,
        crop: Option<Rect>,
        model_dir: &str,
    ) -> std::result::Result<OcrText, String>;
}
