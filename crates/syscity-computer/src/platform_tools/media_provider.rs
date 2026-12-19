//! Vision/media completion seam for mobile tools.

/// A configured provider that can answer one visual lookup.
#[async_trait::async_trait]
pub trait MediaProvider: Send + Sync + std::fmt::Debug {
    /// Ask the configured vision model for a single completion.
    async fn complete_vision(
        &self,
        system_prompt: &str,
        prompt: &str,
        image_base64: &str,
        mime: &str,
        max_tokens: u32,
        temperature: f32,
    ) -> Result<String, String>;
}
