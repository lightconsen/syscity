//! Attachment references and storage seam.

/// A compact reference to a payload in the attachment store.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachmentRef {
    /// Content digest, e.g. `sha256:ab12cd…` (64 hex chars).
    pub digest: String,
    /// MIME type of the stored payload, e.g. `image/png`.
    pub mime: String,
    /// Payload size in bytes.
    pub size: u64,
}

impl AttachmentRef {
    /// Structured JSON form for tool-result `data` payloads.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "digest": self.digest,
            "mime": self.mime,
            "size": self.size,
        })
    }
}

/// Serialize a reference as the single-line machine-readable marker embedded
/// in tool output text.
pub fn render_ref_line(aref: &AttachmentRef) -> String {
    format!(
        "{{\"type\":\"image_ref\",\"digest\":\"{}\",\"mime\":\"{}\",\"size\":{}}}",
        aref.digest, aref.mime, aref.size
    )
}

/// Persistent attachment storage used by mobile tools.
#[async_trait::async_trait]
pub trait AttachmentStore: Send + Sync + std::fmt::Debug {
    /// Store bytes and return a content-addressed reference.
    async fn store_image(&self, bytes: Vec<u8>, mime: &str) -> Result<AttachmentRef, String>;
}
