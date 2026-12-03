//! GatewayClient — unified HTTP client for LLM provider backends
//!
//! Abstracts HTTP request building, authentication, retry logic, and
//! optional TLS fingerprint verification. Providers can delegate their
//! raw HTTP plumbing to a `GatewayClient` instead of each rolling their
//! own `reqwest` boilerplate.
//!
//! # Credential priority chain
//!
//! 1. Environment variable (`SYSCITY_PROVIDER_{NAME}_KEY`)
//! 2. Bearer / OAuth2 token from auth profile
//! 3. API key list from config
//! 4. Single API key from config

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::HeaderMap;
use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::RwLock;
use tracing::warn;

use crate::model_router::Credential;

/// One part of a multipart request.
///
/// Described rather than built, because the retry loop calls its closure more
/// than once and a `reqwest::multipart::Form` is consumed when it is sent — so
/// the form has to be rebuilt from owned data on every attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultipartPart {
    /// A plain form field.
    Text {
        /// Field name.
        name: String,
        /// Field value.
        value: String,
    },
    /// A file field.
    File {
        /// Field name.
        name: String,
        /// The filename the server should see.
        filename: String,
        /// The file's MIME type, when known.
        mime: Option<String>,
        /// The bytes.
        data: Vec<u8>,
    },
}

/// Debug dump of an outgoing request body, gated on
/// `SYSCITY_DEBUG_REQUEST_BODY=1`. Provider-side 400/empty-reply debugging
/// needs the exact bytes a protocol family serialized; this writes them to
/// stderr, which CI logs capture anyway.
fn debug_dump_request_body(path: &str, body: &impl serde::Serialize) {
    if std::env::var("SYSCITY_DEBUG_REQUEST_BODY").as_deref() != Ok("1") {
        return;
    }
    match serde_json::to_string(body) {
        Ok(text) => eprintln!("=== SYSCITY REQUEST BODY ({path}) ===\n{text}\n=== END ==="),
        Err(e) => eprintln!("=== SYSCITY REQUEST BODY ({path}) === serialize error: {e}"),
    }
}

/// Trait abstracting an HTTP client for a single LLM backend.
///
/// Implementors handle connection pooling, auth header injection,
/// request/response serialization, and retry/backoff.
#[async_trait::async_trait]
pub trait GatewayClient: Send + Sync {
    /// POST a JSON body and deserialize the response.
    async fn post_json<T: Serialize + Send + Sync, R: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<R>;

    /// POST a JSON body and return the raw text (for streaming endpoints).
    async fn post_json_text<T: Serialize + Send + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<String>;

    /// POST a JSON body and return the raw `Response` for byte-level
    /// streaming consumption.
    ///
    /// The caller owns the response and is responsible for consuming the
    /// byte stream (e.g. via `response.bytes_stream()`). Auth headers,
    /// extra headers, retries, and timeouts are handled internally.
    async fn post_json_streaming<T: Serialize + Send + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<reqwest::Response>;

    /// POST a multipart body and return the raw `Response`.
    ///
    /// Takes a *description* of the parts rather than a built form, because
    /// retries rebuild the request: a form is consumed when it is sent. Auth
    /// headers, extra headers, retries and timeouts are applied as for the JSON
    /// methods.
    async fn post_multipart_streaming(
        &self,
        path: &str,
        parts: &[MultipartPart],
    ) -> crate::Result<reqwest::Response>;

    /// Update the active credential (e.g. after token refresh or key rotation).
    async fn set_credential(&self, credential: Credential);

    /// Change the request timeout.
    async fn set_timeout(&self, duration: Duration);

    /// GET and return the raw `Response` for status checking (e.g. health
    /// checks). Auth headers, extra headers, retries, and timeouts are handled
    /// internally.
    async fn get(&self, path: &str) -> crate::Result<reqwest::Response>;

    /// Return the configured base URL.
    fn base_url(&self) -> &str;
}

/// HTTP-based `GatewayClient` using `reqwest`.
pub struct HttpGatewayClient {
    pub(crate) inner: reqwest::Client,
    base_url: String,
    pub(crate) credential: Arc<RwLock<Credential>>,
    timeout: RwLock<Duration>,
    max_retries: u32,
    retry_delay: Duration,
    /// Optional per-client token-bucket rate limiter.
    rate_limiter: Option<std::sync::Arc<crate::security::RateLimiter>>,
    /// When `Some(name)`, `ApiKey` credentials use `{name}: {key}` instead of
    /// `Authorization: Bearer {key}`. `BearerToken` / `OAuth2` always use
    /// `Authorization: Bearer {token}`.
    pub(crate) api_key_header: Option<String>,
    /// Static headers injected on every request (User-Agent, version headers,
    /// etc.).
    pub(crate) extra_headers: HeaderMap,
    /// Where a rotated OAuth refresh token belongs. `None` unless the router
    /// registered one — see `set_oauth_refresh_target`.
    oauth_refresh_target: RwLock<Option<OAuthRefreshTarget>>,
}

/// Where a server-rotated OAuth refresh token is written back.
///
/// The `id` is the reference the *user* wrote in
/// `[providers.<name>.oauth] refresh_token = { … }`, not something derived from
/// the provider's internal name: the config key and the preset name differ for
/// aliased providers (e.g. a `[providers.openrouter]` entry of type `open_ai`),
/// and the write-back must land on the reference the reader will look at.
#[derive(Clone)]
pub struct OAuthRefreshTarget {
    /// Backend for `id`, resolved through the handle the router already has.
    pub store: Arc<dyn crate::secrets::SecretStore>,
    /// The refresh token's location.
    pub id: crate::secrets::SecretId,
}

impl std::fmt::Debug for HttpGatewayClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpGatewayClient")
            .field("base_url", &self.base_url)
            .field("max_retries", &self.max_retries)
            .field("rate_limiter", &self.rate_limiter.is_some())
            .finish()
    }
}

/// Whether an SSE body carries at least one visible content block (`text` or
/// `tool_use`). A body with only `thinking` blocks — or none at all — reads
/// as an empty reply downstream.
fn sse_has_visible_content(text: &str) -> bool {
    text.contains("\"type\":\"text\"") || text.contains("\"type\":\"tool_use\"")
}

impl HttpGatewayClient {
    /// Create a new client.
    pub fn new(
        base_url: impl Into<String>,
        credential: Credential,
        timeout: Duration,
    ) -> crate::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| crate::error::SyscityError::ExternalService {
                source: format!("Failed to build HTTP client: {}", e),
                cause: None,
            })?;

        Ok(Self {
            inner: client,
            base_url: base_url.into(),
            credential: Arc::new(RwLock::new(credential)),
            timeout: RwLock::new(timeout),
            max_retries: 3,
            retry_delay: Duration::from_millis(500),
            rate_limiter: None,
            api_key_header: None,
            extra_headers: HeaderMap::new(),
            oauth_refresh_target: RwLock::new(None),
        })
    }

    /// Register where a server-rotated OAuth refresh token must be written
    /// back. Set by the router for OAuth2-backed providers; unset for API-key
    /// providers, whose credentials never rotate.
    pub async fn set_oauth_refresh_target(&self, target: OAuthRefreshTarget) {
        *self.oauth_refresh_target.write().await = Some(target);
    }

    /// Builder: set max retries.
    pub fn with_max_retries(mut self, n: u32) -> Self {
        self.max_retries = n;
        self
    }

    /// Builder: set retry delay.
    pub fn with_retry_delay(mut self, d: Duration) -> Self {
        self.retry_delay = d;
        self
    }

    /// Builder: attach a token-bucket rate limiter to this client.
    pub fn with_rate_limiter(
        mut self,
        limiter: std::sync::Arc<crate::security::RateLimiter>,
    ) -> Self {
        self.rate_limiter = Some(limiter);
        self
    }

    /// Builder: set a custom header name for ApiKey credentials.
    ///
    /// When set, `ApiKey` credentials produce `{name}: {key}` instead of
    /// `Authorization: Bearer {key}`. Useful for providers like Anthropic
    /// (`x-api-key`) and Gemini (`x-goog-api-key`).
    pub fn with_api_key_header(mut self, name: impl Into<String>) -> Self {
        self.api_key_header = Some(name.into());
        self
    }

    /// Builder: set static extra headers injected on every request.
    pub fn with_extra_headers(mut self, headers: HeaderMap) -> Self {
        self.extra_headers = headers;
        self
    }

    /// Return the auth header name and value for a given credential.
    ///
    /// - `ApiKey` + `api_key_header` is `Some` ⇒ `({name}, {key})`
    /// - Everything else ⇒ `("Authorization", "Bearer {token}")`
    pub(crate) fn auth_for_credential(&self, credential: &Credential) -> (&str, String) {
        match (credential, &self.api_key_header) {
            (Credential::ApiKey { key }, Some(header_name)) => (header_name.as_str(), key.clone()),
            _ => ("Authorization", credential.authorization_header()),
        }
    }

    /// Refresh the credential if it's an OAuth2 token that is expired or
    /// expiring soon, and persist a refresh token the server rotated.
    pub(crate) async fn refresh_credential_if_needed(&self) -> crate::Result<()> {
        // The write lock covers only the refresh itself — the store write below
        // is I/O and has no business holding it.
        let outcome = {
            let mut cred = self.credential.write().await;
            cred.refresh_if_needed(&self.inner).await?
        };

        if let Some(new_token) = outcome.rotated_refresh_token {
            self.persist_rotated_refresh_token(&new_token).await;
        }
        Ok(())
    }

    /// Write a rotated refresh token back to the store.
    ///
    /// Failure is logged, not propagated: the request that triggered the
    /// refresh can still proceed with the new in-memory token, and refusing to
    /// serve traffic because a secret could not be persisted would be the worse
    /// trade. The cost of losing a rotation is a stale token on the next start,
    /// which is why it is worth a warning.
    async fn persist_rotated_refresh_token(&self, new_token: &str) {
        let target = self.oauth_refresh_target.read().await.clone();
        let Some(target) = target else {
            warn!(
                "OAuth refresh rotated the refresh token but no store target is registered; \
                 the new token lives in this process's memory only"
            );
            return;
        };

        // `target.id` is a location (`llm-oauth/<provider>/refresh_token`), not
        // a value, so naming it in a log line leaks nothing.
        if let Err(e) = target.store.set(&target.id, new_token).await {
            warn!(
                "Failed to persist the rotated OAuth refresh token at {}: {e}. \
                 This process keeps working; the next start will present the old token",
                target.id
            );
        }
    }

    /// Build the full URL for a path.
    fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_string()
        } else {
            format!("{}{}", self.base_url.trim_end_matches('/'), path)
        }
    }

    /// The header set for one request: the provider's static headers, then auth,
    /// then the request's own defaults.
    ///
    /// Assembled as one map rather than as successive `.header()` calls because
    /// `reqwest`'s `.header()` *appends*: a name that appears both in the
    /// defaults and in `extra_headers` would be sent twice. The OpenAI provider
    /// puts a `Content-Type` in `extra_headers`, so this really happened — and
    /// DeepSeek answers a request carrying two `Content-Type` headers with
    /// `415 Unsupported Media Type`.
    ///
    /// Precedence is deliberate: the request's own headers last, because what a
    /// request is doing outranks a provider's blanket default. Streaming sets
    /// `Accept: text/event-stream`, and a provider's static
    /// `Accept: application/json` must not win over it. Auth goes last of the
    /// shared headers for the same reason — a provider cannot override the
    /// credential actually in use.
    fn request_headers(
        &self,
        auth_name: &str,
        auth_value: &str,
        defaults: &[(&str, &str)],
    ) -> crate::Result<HeaderMap> {
        let mut headers = HeaderMap::with_capacity(defaults.len() + self.extra_headers.len() + 1);

        for (name, value) in &self.extra_headers {
            headers.insert(name.clone(), value.clone());
        }

        let auth = reqwest::header::HeaderName::from_bytes(auth_name.as_bytes()).map_err(|e| {
            crate::error::SyscityError::Validation(format!(
                "unusable auth header name {auth_name}: {e}"
            ))
        })?;
        let value = reqwest::header::HeaderValue::from_str(auth_value).map_err(|e| {
            // The value is a credential: name the header, never the value.
            crate::error::SyscityError::Validation(format!(
                "the {auth_name} header value is not a valid header value: {e}"
            ))
        })?;
        headers.insert(auth, value);

        for (name, value) in defaults {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                crate::error::SyscityError::Validation(format!(
                    "unusable default header name {name}: {e}"
                ))
            })?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|e| {
                crate::error::SyscityError::Validation(format!(
                    "unusable default header value for {}: {e}",
                    name.as_str()
                ))
            })?;
            headers.insert(name, value);
        }

        Ok(headers)
    }

    /// Execute a request with auth, retry, and timeout handling.
    ///
    /// Retries only on transient failures: network timeouts/connection errors
    /// and 5xx server responses. 4xx client errors are returned immediately.
    async fn execute_with_retry<F, Fut>(&self, operation: F) -> crate::Result<reqwest::Response>
    where
        F: Fn() -> Fut + Send,
        Fut: std::future::Future<Output = crate::Result<reqwest::Response>> + Send,
    {
        // Token-bucket rate limit check
        if let Some(ref limiter) = self.rate_limiter {
            let user_id = crate::security::UserId::new(&self.base_url);
            match limiter.check(&user_id).await {
                crate::security::RateLimitResult::Allowed { .. } => {}
                crate::security::RateLimitResult::Denied { retry_after_secs } => {
                    return Err(crate::error::SyscityError::ExternalService {
                        source: format!("Rate limited: retry after {} seconds", retry_after_secs),
                        cause: None,
                    });
                }
            }
        }

        let mut last_error = None;

        for attempt in 0..=self.max_retries {
            match operation().await {
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    let err = crate::error::SyscityError::ExternalService {
                        source: format!("HTTP {}: {}", status, body),
                        cause: None,
                    };

                    // 4xx client errors are not retried. 501 (Not
                    // Implemented) is also permanent — a capability gap, not
                    // a transient server fault.
                    if status.is_client_error()
                        || status.as_u16() == 501
                        || attempt == self.max_retries
                    {
                        return Err(err);
                    }

                    last_error = Some(err);
                }
                Err(e) => {
                    if !is_retryable_error(&e) || attempt == self.max_retries {
                        return Err(e);
                    }
                    last_error = Some(e);
                }
            }

            if attempt < self.max_retries {
                if let Some(ref err) = last_error {
                    let delay = self.retry_delay * 2_u32.pow(attempt);
                    warn!(
                        "Request failed (attempt {}/{}), retrying in {:?}: {}",
                        attempt + 1,
                        self.max_retries + 1,
                        delay,
                        err
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }

        Err(last_error.unwrap_or_else(|| crate::error::SyscityError::ExternalService {
            source: "All retry attempts exhausted".to_string(),
            cause: None,
        }))
    }
}

/// Whether a transport / connection-level error is worth retrying.
///
/// This function is called only for transport failures (not HTTP response
/// errors) — [`execute_with_retry`] handles 5xx server errors directly in
/// the status-code branch before reaching here.  The name focuses on the
/// "should we retry?" question rather than the error category.
fn is_retryable_error(e: &crate::error::SyscityError) -> bool {
    match e {
        crate::error::SyscityError::Http(req_err) => req_err.is_timeout() || req_err.is_connect(),
        crate::error::SyscityError::ExternalService { source, .. } => {
            let s = source.to_lowercase();
            s.contains("timeout")
                || s.contains("timed out")
                || s.contains("connection")
                || s.contains("overloaded")
                || s.contains("service unavailable")
        }
        _ => false,
    }
}

#[async_trait::async_trait]
impl GatewayClient for HttpGatewayClient {
    async fn post_json<T: Serialize + Send + Sync, R: DeserializeOwned + Send>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<R> {
        let url = self.url(path);
        let credential = self.credential.read().await.clone();
        let (auth_name, auth_value) = self.auth_for_credential(&credential);
        let timeout = *self.timeout.read().await;
        debug_dump_request_body(path, body);

        let resp = self
            .execute_with_retry(|| {
                let url = url.clone();
                let auth_value = auth_value.clone();
                async move {
                    let headers = self.request_headers(
                        auth_name,
                        &auth_value,
                        &[("Content-Type", "application/json")],
                    )?;

                    self.inner
                        .post(&url)
                        .timeout(timeout)
                        .headers(headers)
                        .json(body)
                        .send()
                        .await
                        .map_err(crate::error::SyscityError::Http)
                }
            })
            .await?;

        resp.json::<R>()
            .await
            .map_err(|e| crate::error::SyscityError::ExternalService {
                source: format!("Failed to deserialize response: {}", e),
                cause: None,
            })
    }

    async fn post_json_text<T: Serialize + Send + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<String> {
        let url = self.url(path);
        let credential = self.credential.read().await.clone();
        let (auth_name, auth_value) = self.auth_for_credential(&credential);
        let timeout = *self.timeout.read().await;
        debug_dump_request_body(path, body);

        let resp = self
            .execute_with_retry(|| {
                let url = url.clone();
                let auth_value = auth_value.clone();
                async move {
                    let headers = self.request_headers(
                        auth_name,
                        &auth_value,
                        &[("Content-Type", "application/json")],
                    )?;

                    self.inner
                        .post(&url)
                        .timeout(timeout)
                        .headers(headers)
                        .json(body)
                        .send()
                        .await
                        .map_err(crate::error::SyscityError::Http)
                }
            })
            .await?;

        resp.text()
            .await
            .map_err(|e| crate::error::SyscityError::ExternalService {
                source: format!("Failed to read response body: {}", e),
                cause: None,
            })
    }

    async fn post_multipart_streaming(
        &self,
        path: &str,
        parts: &[MultipartPart],
    ) -> crate::Result<reqwest::Response> {
        let url = self.url(path);
        let credential = self.credential.read().await.clone();
        let (auth_name, auth_value) = self.auth_for_credential(&credential);
        let timeout = *self.timeout.read().await;

        self.execute_with_retry(|| {
            let url = url.clone();
            let auth_value = auth_value.clone();
            // Rebuilt on every attempt: a `Form` is consumed by `multipart()`,
            // so a retry that reused one would send an empty body.
            async move {
                let mut form = reqwest::multipart::Form::new();
                for part in parts {
                    match part {
                        MultipartPart::Text { name, value } => {
                            form = form.text(name.clone(), value.clone());
                        }
                        MultipartPart::File { name, filename, mime, data } => {
                            let mut piece = reqwest::multipart::Part::bytes(data.clone())
                                .file_name(filename.clone());
                            if let Some(mime) = mime {
                                piece = piece.mime_str(mime).map_err(|e| {
                                    crate::error::SyscityError::Validation(format!(
                                        "unusable MIME type for multipart field {name}: {e}"
                                    ))
                                })?;
                            }
                            form = form.part(name.clone(), piece);
                        }
                    }
                }

                let mut headers = self.request_headers(auth_name, &auth_value, &[])?;
                // `multipart()` sets its own `Content-Type` with the boundary it
                // chose, and appends rather than replaces — so a provider's
                // static `Content-Type: application/json` would ride along next
                // to it. The body is the authority here.
                headers.remove(reqwest::header::CONTENT_TYPE);

                self.inner
                    .post(&url)
                    .timeout(timeout)
                    .headers(headers)
                    .multipart(form)
                    .send()
                    .await
                    .map_err(crate::error::SyscityError::Http)
            }
        })
        .await
    }

    async fn post_json_streaming<T: Serialize + Send + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> crate::Result<reqwest::Response> {
        let url = self.url(path);
        debug_dump_request_body(path, body);
        let credential = self.credential.read().await.clone();
        let (auth_name, auth_value) = self.auth_for_credential(&credential);

        // `SYSCITY_EMPTY_STREAM_RETRY=1`: buffer the SSE body and retry when
        // the relay terminates a stream with no visible content blocks
        // (thinking-only, finish=stop) — a transport-level flake observed on
        // some relays where the identical request succeeds on re-issue. Off
        // by default; the eval workflows enable it. Bounded: two extra
        // attempts, then the last body flows downstream unchanged (an
        // honestly-empty reply still reaches the caller's own nudge logic).
        let empty_retry = std::env::var("SYSCITY_EMPTY_STREAM_RETRY").as_deref() == Ok("1");
        if !empty_retry {
            return self
                .execute_with_retry(|| {
                    let url = url.clone();
                    let auth_value = auth_value.clone();
                    async move {
                        let headers = self.request_headers(
                            auth_name,
                            &auth_value,
                            &[
                                ("Content-Type", "application/json"),
                                ("Accept", "text/event-stream"),
                            ],
                        )?;

                        self.inner
                            .post(&url)
                            .headers(headers)
                            .json(body)
                            .send()
                            .await
                            .map_err(crate::error::SyscityError::Http)
                    }
                })
                .await;
        }

        let mut attempt = 0usize;
        loop {
            let resp = self
                .execute_with_retry(|| {
                    let url = url.clone();
                    let auth_value = auth_value.clone();
                    async move {
                        let headers = self.request_headers(
                            auth_name,
                            &auth_value,
                            &[
                                ("Content-Type", "application/json"),
                                ("Accept", "text/event-stream"),
                            ],
                        )?;

                        self.inner
                            .post(&url)
                            .headers(headers)
                            .json(body)
                            .send()
                            .await
                            .map_err(crate::error::SyscityError::Http)
                    }
                })
                .await?;

            let status = resp.status();
            let headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            let completed = text.contains("message_stop");
            let has_visible = sse_has_visible_content(&text);

            if has_visible || !completed || attempt >= 2 {
                // A stream that never completed is a transport error, not an
                // empty reply — hand it downstream so the caller's error
                // handling sees the truncation. Same for the last attempt.
                let mut builder = http::Response::builder().status(status.as_u16());
                for (name, value) in headers {
                    if let Some(name) = name {
                        builder = builder.header(name, value);
                    }
                }
                let http_resp = builder.body(text).map_err(|e| {
                    crate::error::SyscityError::ExternalService {
                        source: format!("failed to reassemble streamed body: {e}"),
                        cause: None,
                    }
                })?;
                return Ok(reqwest::Response::from(http_resp));
            }
            attempt += 1;
            tracing::warn!(
                "Stream from {path} completed with no visible content (attempt {attempt}/3); retrying"
            );
        }
    }

    async fn get(&self, path: &str) -> crate::Result<reqwest::Response> {
        let url = self.url(path);
        let credential = self.credential.read().await.clone();
        let (auth_name, auth_value) = self.auth_for_credential(&credential);
        let timeout = *self.timeout.read().await;

        self.execute_with_retry(|| {
            let url = url.clone();
            let auth_value = auth_value.clone();
            async move {
                let headers = self.request_headers(auth_name, &auth_value, &[])?;

                self.inner
                    .get(&url)
                    .timeout(timeout)
                    .headers(headers)
                    .send()
                    .await
                    .map_err(crate::error::SyscityError::Http)
            }
        })
        .await
    }

    async fn set_credential(&self, credential: Credential) {
        let mut cred = self.credential.write().await;
        *cred = credential;
    }

    async fn set_timeout(&self, duration: Duration) {
        let mut t = self.timeout.write().await;
        *t = duration;
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[derive(Serialize)]
    struct TestBody {
        msg: String,
    }

    #[test]
    fn test_url_building() {
        let client = HttpGatewayClient::new(
            "https://api.example.com/v1",
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(client.url("/chat/completions"), "https://api.example.com/v1/chat/completions");
        assert_eq!(client.url("https://other.com/path"), "https://other.com/path");
    }

    #[test]
    fn test_builder_chain() {
        let client = HttpGatewayClient::new(
            "https://api.example.com",
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_max_retries(5)
        .with_retry_delay(Duration::from_secs(1));

        assert_eq!(client.max_retries, 5);
        assert_eq!(client.retry_delay, Duration::from_secs(1));
    }

    #[test]
    fn test_rate_limiter_builder() {
        let limiter = std::sync::Arc::new(crate::security::RateLimiter::new(10, 1.0));
        let client = HttpGatewayClient::new(
            "https://api.example.com",
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_rate_limiter(limiter);

        assert!(client.rate_limiter.is_some());
    }

    #[tokio::test]
    async fn set_timeout_is_applied_to_requests() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(200)))
            .mount(&server)
            .await;

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap();
        client.set_timeout(Duration::from_millis(50)).await;

        let result = client
            .post_json::<TestBody, serde_json::Value>("/slow", &TestBody { msg: "hi".to_string() })
            .await;

        match result {
            Err(crate::error::SyscityError::Http(e)) if e.is_timeout() => {}
            other => panic!("expected timeout Http error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn client_error_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .expect(1)
            .mount(&server)
            .await;

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_max_retries(3)
        .with_retry_delay(Duration::from_millis(10));

        let result = client
            .post_json::<TestBody, serde_json::Value>("/chat", &TestBody { msg: "hi".to_string() })
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn not_implemented_is_not_retried() {
        // 501 is a permanent capability gap (e.g. a cloud relay without
        // streaming support) — retrying just adds latency before the same
        // answer.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(
                ResponseTemplate::new(501)
                    .set_body_string("{\"error\":\"streaming not supported\"}"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_max_retries(3)
        .with_retry_delay(Duration::from_millis(10));

        let result = client
            .post_json::<TestBody, serde_json::Value>("/chat", &TestBody { msg: "hi".to_string() })
            .await;

        match result {
            Err(crate::error::SyscityError::ExternalService { source, .. }) => {
                assert!(source.starts_with("HTTP 501"), "source: {source}");
            }
            other => panic!("expected ExternalService 501 error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn server_error_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_max_retries(3)
        .with_retry_delay(Duration::from_millis(10));

        let result = client
            .post_json::<TestBody, serde_json::Value>("/chat", &TestBody { msg: "hi".to_string() })
            .await;

        assert!(result.is_ok());
    }

    /// The whole point of `RefreshOutcome`: a refresh token the server rotated
    /// must reach the store, because the server has just invalidated the old
    /// one. Dropping it means the next process start presents a dead token.
    #[tokio::test]
    async fn rotated_refresh_token_is_written_back_to_the_store() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "rotated-refresh",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&server)
            .await;

        // A hermetic file-backed store: no keyring, no `~/.syscity`.
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn crate::secrets::SecretStore> =
            Arc::new(crate::secrets::FileStore::with_root("llm-oauth", dir.path().to_path_buf()));
        let id = crate::secrets::SecretId::new("llm-oauth", "grok", "refresh_token");
        store.set(&id, "original-refresh").await.unwrap();

        let credential = Credential::OAuth2 {
            access_token: String::new(),
            refresh_token: Some("original-refresh".to_string()),
            // Expired on purpose so the refresh runs on the next request.
            expires_at: chrono::Utc::now() - chrono::Duration::seconds(1),
            token_url: format!("{}/token", server.uri()),
            client_id: "test-client".to_string(),
            client_secret: None,
            scope: None,
        };
        let client =
            HttpGatewayClient::new("http://unused.invalid", credential, Duration::from_secs(5))
                .unwrap();
        client
            .set_oauth_refresh_target(OAuthRefreshTarget {
                store: store.clone(),
                id: id.clone(),
            })
            .await;

        client.refresh_credential_if_needed().await.unwrap();

        assert_eq!(store.get(&id).await.unwrap().as_deref(), Some("rotated-refresh"));
    }

    /// Without a registered target the refresh must still succeed — the
    /// write-back is an optimisation for the next start, not a request-path
    /// dependency.
    #[tokio::test]
    async fn refresh_succeeds_without_a_registered_target() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "rotated-refresh",
                "expires_in": 3600,
            })))
            .mount(&server)
            .await;

        let credential = Credential::OAuth2 {
            access_token: String::new(),
            refresh_token: Some("original-refresh".to_string()),
            expires_at: chrono::Utc::now() - chrono::Duration::seconds(1),
            token_url: format!("{}/token", server.uri()),
            client_id: "test-client".to_string(),
            client_secret: None,
            scope: None,
        };
        let client =
            HttpGatewayClient::new("http://unused.invalid", credential, Duration::from_secs(5))
                .unwrap();

        client.refresh_credential_if_needed().await.unwrap();
    }

    /// Fails a request that carries any header more than once.
    ///
    /// A duplicate is invisible over a lenient server, so tests that care about
    /// it reject the request explicitly rather than merely checking that a
    /// header is present.
    struct NoDuplicateHeaders;

    impl wiremock::Match for NoDuplicateHeaders {
        fn matches(&self, request: &wiremock::Request) -> bool {
            let mut seen = std::collections::HashSet::new();
            request
                .headers
                .iter()
                .all(|(name, _)| seen.insert(name.clone()))
        }
    }

    /// A header a provider puts in `extra_headers` must be *replaced*, not
    /// appended next to the one the client sets.
    ///
    /// The OpenAI provider registers `Content-Type: application/json` as a
    /// static header while `post_json`/`post_json_streaming` also set one. With
    /// `reqwest`'s `.header()` (which appends) that produced two `Content-Type`
    /// headers per request, and DeepSeek rejects such a request with
    /// `415 Unsupported Media Type: Expected request with Content-Type:
    /// application/json`.
    #[tokio::test]
    async fn provider_headers_do_not_duplicate_the_client_content_type() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .and(NoDuplicateHeaders)
            // One plain request and one streaming request.
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(2)
            .mount(&server)
            .await;

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        extra_headers.insert("User-Agent", reqwest::header::HeaderValue::from_static("curl/8.7.1"));

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_extra_headers(extra_headers);

        let result = client
            .post_json::<TestBody, serde_json::Value>("/chat", &TestBody { msg: "hi".to_string() })
            .await;
        assert!(result.is_ok(), "request rejected: {result:?}");

        let result = client
            .post_json_streaming("/chat", &TestBody { msg: "hi".to_string() })
            .await;
        assert!(result.is_ok(), "streaming request rejected: {result:?}");
    }

    /// The request's own headers win over a provider's blanket defaults.
    ///
    /// Streaming needs `Accept: text/event-stream`, and the OpenAI provider
    /// registers `Accept: application/json` for every request. If the blanket
    /// value won, a stream request would ask for a whole JSON document and the
    /// caller would hang waiting for events that never come.
    #[tokio::test]
    async fn the_requests_own_headers_win_over_provider_defaults() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat"))
            .and(wiremock::matchers::header("Accept", "text/event-stream"))
            .respond_with(ResponseTemplate::new(200).set_body_string("data: {}\n\n"))
            .expect(1)
            .mount(&server)
            .await;

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_extra_headers(extra_headers);

        client
            .post_json_streaming("/chat", &TestBody { msg: "hi".to_string() })
            .await
            .expect("the stream request should have asked for SSE");
    }

    /// A `Content-Type` a provider registers must not poison a multipart body,
    /// whose own boundary-bearing `Content-Type` is the only correct one.
    #[tokio::test]
    async fn a_provider_content_type_does_not_break_multipart() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/audio/transcriptions"))
            .and(NoDuplicateHeaders)
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        let client = HttpGatewayClient::new(
            server.uri(),
            Credential::api_key("test"),
            Duration::from_secs(30),
        )
        .unwrap()
        .with_extra_headers(extra_headers);

        let parts = [MultipartPart::Text {
            name: "model".to_string(),
            value: "w".to_string(),
        }];
        client
            .post_multipart_streaming("/audio/transcriptions", &parts)
            .await
            .expect("a multipart request should carry exactly one Content-Type");
    }

    #[test]
    fn sse_visibility_detection() {
        let good = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\"}}";
        assert!(sse_has_visible_content(good));
        let thinking_only = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\nevent: message_stop";
        assert!(!sse_has_visible_content(thinking_only));
        assert!(!sse_has_visible_content(""));
    }
}
