//! `SecretStore` unified abstraction layer.
//!
//! Defines the logical secret identifier, origin classification, backend trait
//! and storage tiers. The existing `SecretResolver` (env/file/exec reference
//! resolution) coexists with this layer: the resolver turns config "references"
//! into values, the store handles key/value persistence.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
// `warn!` is only reached in the `#[cfg(not(test))]` arm of `new_at_root`.
#[cfg_attr(test, allow(unused_imports))]
use tracing::warn;
use zeroize::Zeroize;

use crate::error::SyscityError;
use crate::secrets::file_store::{load_or_create_master_key, FileStore};
use crate::secrets::in_memory::MemoryStore;
#[cfg(feature = "keyring")]
use crate::secrets::keyring_store::{probe_keyring, KeyringStore};

/// Logical secret identifier — a value is an entry in a Tier 1/2 backend; a
/// reference is a key in config.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretId {
    /// Namespace: "llm" | "mcp" | "mcp-env" | "mcp-oauth" | "channel" |
    /// "webhook" | "security" | "plugin".
    pub namespace: String,
    /// Entity: provider / server_id / channel id / fixed name.
    pub entity: String,
    /// Kind: "api_key" | "refresh_token" | "access_token" | "secret".
    pub kind: String,
}

impl SecretId {
    /// Construct a new secret id.
    pub fn new(namespace: &str, entity: &str, kind: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            entity: entity.to_string(),
            kind: kind.to_string(),
        }
    }

    /// Shortcut — kind defaults to "secret".
    pub fn secret(namespace: &str, entity: &str) -> Self {
        Self::new(namespace, entity, "secret")
    }
}

impl fmt::Display for SecretId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.namespace, self.entity, self.kind)
    }
}

/// Storage tiers (maps to Tier 1-3 in the design doc).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStoreTier {
    /// OS keyring (default; macOS Keychain / Windows DPAPI / Linux Secret
    /// Service).
    Keyring,
    /// 0600 file fallback (`~/.syscity/secrets/{namespace}/{entity}.toml`).
    File,
    /// Memory only (zeroize).
    Memory,
}

/// A config-level reference into the secret store.
///
/// Serialized in config as `{ namespace = "...", entity = "...", kind = "..." }`
/// (e.g. a provider's `api_key = { namespace = "llm", entity = "anthropic", kind = "api_key" }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRef {
    /// Namespace ("llm" | "mcp-env" | "channel" | ...).
    pub namespace: String,
    /// Entity (provider / server_id / channel id).
    pub entity: String,
    /// Kind ("api_key" | "refresh_token" | "secret").
    pub kind: String,
}

impl StoreRef {
    /// Construct a new store reference.
    pub fn new(namespace: &str, entity: &str, kind: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            entity: entity.to_string(),
            kind: kind.to_string(),
        }
    }

    /// Convert into the equivalent `SecretId`.
    pub fn to_secret_id(&self) -> SecretId {
        SecretId::new(&self.namespace, &self.entity, &self.kind)
    }
}

impl fmt::Display for StoreRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.namespace, self.entity, self.kind)
    }
}

/// Unified backend storage trait.
///
/// Uses `async_trait` so it is dyn-compatible (`Arc<dyn SecretStore>` for
/// backend routing). The whole-map methods (`get_all`/`set_all`/...) default
/// to "unsupported" — backends without a per-entity layout (memory) leave them
/// unimplemented.
#[async_trait::async_trait]
pub trait SecretStore: Send + Sync {
    /// Read a secret; returns `Ok(None)` when absent or unreadable.
    async fn get(&self, id: &SecretId) -> crate::Result<Option<String>>;

    /// Write (overwrite) a secret.
    async fn set(&self, id: &SecretId, value: &str) -> crate::Result<()>;

    /// Delete a secret (missing is not an error).
    async fn delete(&self, id: &SecretId) -> crate::Result<()>;

    /// Whether a secret exists.
    async fn has(&self, id: &SecretId) -> bool;

    /// Read an entity's whole map (missing → empty map).
    async fn get_all(&self, _entity: &str) -> crate::Result<HashMap<String, String>> {
        Err(SyscityError::Internal("get_all is not supported by this backend".to_string()))
    }

    /// Overwrite an entity's whole map.
    async fn set_all(&self, _entity: &str, _map: &HashMap<String, String>) -> crate::Result<()> {
        Err(SyscityError::Internal("set_all is not supported by this backend".to_string()))
    }

    /// Delete an entity's whole store (missing is not an error).
    async fn delete_entity(&self, _entity: &str) -> crate::Result<()> {
        Err(SyscityError::Internal(
            "delete_entity is not supported by this backend".to_string(),
        ))
    }

    /// Whether an entity already has stored data.
    async fn has_entity(&self, _entity: &str) -> bool {
        false
    }
}

/// Redacted Debug: the `SecretId` is shown, values are never visible.
impl fmt::Debug for dyn SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretStore { .. }")
    }
}

/// Layered backend: reads prefer the primary (keyring) and fall back to the
/// secondary (file) on a miss; writes always go to the primary. Deletes clear
/// both. Used while legacy file data may still exist alongside a live keyring.
///
/// Compiled only with the `keyring` feature — without it routing is always
/// file-backed and no keychain access is possible.
#[cfg(feature = "keyring")]
#[derive(Debug)]
struct FallbackStore {
    primary: Arc<dyn SecretStore>,
    secondary: Arc<dyn SecretStore>,
}

#[cfg(feature = "keyring")]
#[async_trait::async_trait]
impl SecretStore for FallbackStore {
    async fn get(&self, id: &SecretId) -> crate::Result<Option<String>> {
        match self.primary.get(id).await {
            Ok(Some(v)) => Ok(Some(v)),
            _ => self.secondary.get(id).await,
        }
    }

    async fn set(&self, id: &SecretId, value: &str) -> crate::Result<()> {
        self.primary.set(id, value).await
    }

    async fn delete(&self, id: &SecretId) -> crate::Result<()> {
        self.primary.delete(id).await?;
        self.secondary.delete(id).await
    }

    async fn has(&self, id: &SecretId) -> bool {
        self.primary.has(id).await || self.secondary.has(id).await
    }

    async fn get_all(&self, entity: &str) -> crate::Result<HashMap<String, String>> {
        if self.primary.has_entity(entity).await {
            self.primary.get_all(entity).await
        } else {
            self.secondary.get_all(entity).await
        }
    }

    async fn set_all(&self, entity: &str, map: &HashMap<String, String>) -> crate::Result<()> {
        self.primary.set_all(entity, map).await
    }

    async fn delete_entity(&self, entity: &str) -> crate::Result<()> {
        self.primary.delete_entity(entity).await?;
        self.secondary.delete_entity(entity).await
    }

    async fn has_entity(&self, entity: &str) -> bool {
        self.primary.has_entity(entity).await || self.secondary.has_entity(entity).await
    }
}

/// Whether the OS keyring backend is enabled and probed available.
///
/// Read only from `new_at_root`'s `#[cfg(not(test))]` arm, so it is dead in a
/// test build — hence the allowance; production uses it.
#[cfg(feature = "keyring")]
#[allow(dead_code)]
fn keyring_available() -> bool {
    probe_keyring()
}

/// Without the `keyring` feature the keychain is never touched.
#[cfg(not(feature = "keyring"))]
#[allow(dead_code)]
fn keyring_available() -> bool {
    false
}

/// Instance handle owning the secret-store backends for one gateway instance.
///
/// Replaces the former process-global `OnceLock`s for the shared memory backend
/// and the master key: a process may construct more than one handle (with
/// distinct roots) and each holds isolated secrets, which also makes tests
/// hermetic. Behaviour for the default single-instance case is unchanged — the
/// same `~/.syscity/secrets` root, the same 0600 encrypted file store, and the
/// same master-key source priority.
///
/// Construct exactly once at gateway startup and thread through
/// [`crate::gateway::GatewayState`].
pub struct SecretStoreHandle {
    root: PathBuf,
    master_key: Option<Arc<crate::secrets::file_store::MasterKey>>,
    memory: Arc<dyn SecretStore>,
    prefer_keyring: bool,
}

impl fmt::Debug for SecretStoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStoreHandle")
            .field("root", &self.root)
            .field("master_key", &self.master_key.as_ref().map(|_| "MasterKey([REDACTED])"))
            .field("prefer_keyring", &self.prefer_keyring)
            .finish()
    }
}

impl SecretStoreHandle {
    /// Production handle at the default root (`~/.syscity/secrets`), loading (or
    /// creating) the master key once from the OS keyring or the 0600 file.
    ///
    /// Under `cfg(test)` the key is left unset so the unit-test binary never
    /// touches the real home directory or keychain; use [`Self::with_root`] for
    /// hermetic tests that need encryption.
    pub fn new() -> Self {
        Self::new_at_root(crate::secrets::secrets_root_dir())
    }

    /// Production handle rooted at an explicit directory.
    ///
    /// Identical to [`Self::new`] in backend selection (OS keyring preference
    /// is preserved), but the storage root is supplied by the caller. This is
    /// how the gateway keeps secrets aligned with its injected
    /// [`crate::dirs::SyscityPaths`] root: `new_at_root(paths.secrets_dir())`.
    /// Passing the default root produces exactly the same handle as
    /// [`Self::new`].
    ///
    /// For hermetic tests that must not touch the OS keyring, use
    /// [`Self::with_root`] instead.
    pub fn new_at_root(root: PathBuf) -> Self {
        #[cfg(not(test))]
        let prefer_keyring = keyring_available();
        #[cfg(test)]
        let prefer_keyring = false;

        #[cfg(not(test))]
        let master_key = match load_or_create_master_key(&root, prefer_keyring) {
            Ok(key) => key.map(Arc::new),
            Err(e) => {
                warn!("Cannot load master key; secrets stored unencrypted: {e}");
                None
            }
        };
        #[cfg(test)]
        let master_key: Option<Arc<crate::secrets::file_store::MasterKey>> = None;

        Self {
            root,
            master_key,
            memory: Arc::new(MemoryStore::new()),
            prefer_keyring,
        }
    }

    /// Handle rooted at an explicit directory, with its own master key file.
    ///
    /// Used for tests and for embedding more than one instance in a process.
    /// The OS keyring is never consulted, so two handles rooted at different
    /// directories never share a key.
    pub fn with_root(root: PathBuf) -> crate::Result<Self> {
        let master_key = load_or_create_master_key(&root, false)?.map(Arc::new);
        Ok(Self {
            root,
            master_key,
            memory: Arc::new(MemoryStore::new()),
            prefer_keyring: false,
        })
    }

    /// The storage root this handle owns.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A file backend for `namespace` bound to this handle's root and key.
    pub fn file_store(&self, namespace: &str) -> FileStore {
        FileStore::with_root_and_key(namespace, self.root.clone(), self.master_key.clone())
    }

    /// The handle's shared memory-only backend (short-lived secrets).
    pub fn memory_store(&self) -> Arc<dyn SecretStore> {
        self.memory.clone()
    }

    /// Backend routing — picks a backend based on the secret id.
    pub fn choose(&self, id: &SecretId) -> Arc<dyn SecretStore> {
        self.choose_with(id, self.prefer_keyring)
    }

    /// Like `choose` but with an explicit keyring preference (test hook).
    pub fn choose_with(&self, id: &SecretId, prefer_keyring: bool) -> Arc<dyn SecretStore> {
        // OAuth access tokens are short-lived → memory only. This is scoped to
        // the OAuth namespaces: channel credentials may also use the
        // `access_token` kind but are long-lived and must persist.
        //
        // For both, only the refresh token is persisted; the access token is
        // re-acquired from it on the next start. `llm-oauth` mirrors
        // `mcp-oauth` here — without this arm an `llm-oauth/.../access_token`
        // would be written to the encrypted file store instead.
        if (id.namespace == "mcp-oauth" || id.namespace == "llm-oauth") && id.kind == "access_token"
        {
            return self.memory_store();
        }
        self.route_with(&id.namespace, prefer_keyring)
    }

    /// Namespace-level routing — every secret in a namespace shares a backend.
    pub fn route(&self, namespace: &str) -> Arc<dyn SecretStore> {
        self.route_with(namespace, self.prefer_keyring)
    }

    /// Like `route` but with an explicit keyring preference (test hook).
    ///
    /// Without the `keyring` feature `prefer_keyring` is ignored and routing is
    /// always file-backed.
    pub fn route_with(&self, namespace: &str, prefer_keyring: bool) -> Arc<dyn SecretStore> {
        #[cfg(feature = "keyring")]
        {
            if prefer_keyring {
                return Arc::new(FallbackStore {
                    primary: Arc::new(KeyringStore::new(namespace)),
                    secondary: Arc::new(self.file_store(namespace)),
                });
            }
        }
        let _ = prefer_keyring;
        Arc::new(self.file_store(namespace))
    }

    /// Resolve a store reference to its current value via backend routing.
    pub async fn resolve_store_ref(&self, r: &StoreRef) -> crate::Result<Option<String>> {
        let id = r.to_secret_id();
        self.choose(&id).get(&id).await
    }

    /// Resolve a store reference into a zeroized secret value.
    ///
    /// Returns `Ok(None)` when the referenced secret is absent or unreadable.
    pub async fn resolve_secret_or_ref(&self, r: &StoreRef) -> crate::Result<Option<SecretValue>> {
        Ok(self.resolve_store_ref(r).await?.map(SecretValue::new))
    }

    /// Mirror sensitive channel credentials into the secret store (namespace
    /// `channel`, entity = channel id, kind = credential key).
    ///
    /// The plaintext `credentials` entries are kept for backward compatibility;
    /// `secrets migrate` removes them from config once the store copy exists.
    pub async fn persist_channel_secrets(
        &self,
        channel: &str,
        credentials: &HashMap<String, String>,
    ) -> crate::Result<()> {
        let store = self.route("channel");
        for kind in SENSITIVE_CHANNEL_CREDENTIALS {
            if let Some(value) = credentials.get(*kind) {
                if !value.is_empty() {
                    store
                        .set(&SecretId::new("channel", channel, kind), value)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Resolve a channel credential: the secret store (namespace `channel`) is
    /// authoritative; the legacy plaintext `credentials` map is the fallback for
    /// pre-migration configs.
    pub async fn resolve_channel_credential(
        &self,
        channel: &str,
        kind: &str,
        legacy: Option<&str>,
    ) -> crate::Result<Option<SecretValue>> {
        let id = SecretId::new("channel", channel, kind);
        match self.route("channel").get(&id).await {
            Ok(Some(value)) if !value.is_empty() => Ok(Some(SecretValue::new(value))),
            _ => Ok(legacy
                .filter(|value| !value.is_empty())
                .map(SecretValue::new)),
        }
    }

    /// Resolve an OAuth client secret: the secret store (namespace `security`,
    /// entity = `oauth-{provider}`, kind = `client_secret`) is authoritative;
    /// the legacy plaintext `client_secret` config field is the fallback.
    ///
    /// Provider must be a stable slug (e.g. `"github"` / `"google"`) so each
    /// provider's credential is stored under its own entity.
    pub async fn resolve_oauth_client_secret(
        &self,
        provider: &str,
        legacy: Option<&str>,
    ) -> crate::Result<Option<SecretValue>> {
        let id = SecretId::new("security", &format!("oauth-{provider}"), "client_secret");
        match self.route("security").get(&id).await {
            Ok(Some(value)) if !value.is_empty() => Ok(Some(SecretValue::new(value))),
            _ => Ok(legacy
                .filter(|value| !value.is_empty())
                .map(SecretValue::new)),
        }
    }
}

impl Default for SecretStoreHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// Zeroized secret value — the underlying string is wiped on drop so transient
/// secret material is not left dangling on the heap.
pub struct SecretValue(String);

impl SecretValue {
    /// Wrap a secret string.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// View the secret.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the value is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Take ownership of the underlying string. The (now empty) wrapper is
    /// dropped normally and zeroizes nothing.
    pub fn into_inner(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Clone for SecretValue {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// Values are never logged — only the type name.
impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretValue([REDACTED])")
    }
}

impl Zeroize for SecretValue {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Credential keys that hold sensitive values and are mirrored into the secret
/// store when a channel is written. Identifiers (`app_id`, `phone_number_id`,
/// `bot_qq`, ...) are intentionally excluded — they are not secrets.
pub const SENSITIVE_CHANNEL_CREDENTIALS: &[&str] = &[
    "token",
    "bot_token",
    "access_token",
    "app_secret",
    "signing_secret",
    "webhook_verify_token",
    "verify_token",
    "webhook_secret",
    "encrypt_key",
    "encryption_key",
    "api_password",
    "account",
    "secret",
];

// ─────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A hermetic handle rooted at a unique temp directory, with its own master
    /// key file so encryption is exercised without touching the real home dir.
    fn temp_handle(name: &str) -> (SecretStoreHandle, PathBuf) {
        let root = std::env::temp_dir()
            .join(format!("syscity_secret_handle_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let handle = SecretStoreHandle::with_root(root.clone()).expect("isolated handle");
        (handle, root)
    }

    /// In-memory `CredentialBackend` used to exercise the layered store without
    /// a live OS keychain — GitHub Actions runners have no secret-service
    /// daemon, so a real keyring must never be required by unit tests.
    #[cfg(feature = "keyring")]
    #[derive(Debug, Default)]
    struct MemoryCredentialBackend {
        entries: std::sync::Mutex<HashMap<(String, String), String>>,
    }

    #[cfg(feature = "keyring")]
    use crate::secrets::keyring_store::CredentialBackend;

    #[cfg(feature = "keyring")]
    impl CredentialBackend for MemoryCredentialBackend {
        fn get(&self, service: &str, user: &str) -> crate::Result<Option<String>> {
            let entries = self.entries.lock().unwrap();
            Ok(entries
                .get(&(service.to_string(), user.to_string()))
                .cloned())
        }

        fn set(&self, service: &str, user: &str, value: &str) -> crate::Result<()> {
            let mut entries = self.entries.lock().unwrap();
            entries.insert((service.to_string(), user.to_string()), value.to_string());
            Ok(())
        }

        fn delete(&self, service: &str, user: &str) -> crate::Result<()> {
            let mut entries = self.entries.lock().unwrap();
            entries.remove(&(service.to_string(), user.to_string()));
            Ok(())
        }
    }

    #[cfg(feature = "keyring")]
    #[test]
    fn test_route_with_keyring_is_layered() {
        // A layered store delegates to a concrete backend only for leaf ops;
        // exercise it through the trait to prove the chain works end to end.
        // The primary is backed by an in-memory credential backend so the
        // layering logic is covered without a real keychain.
        let (_, root) = temp_handle("keyring_layered");
        let store = Arc::new(FallbackStore {
            primary: Arc::new(KeyringStore::with_backend(
                "mcp-env",
                Arc::new(MemoryCredentialBackend::default()),
            )),
            secondary: Arc::new(FileStore::with_root_and_key("mcp-env", root.clone(), None)),
        });
        let id = SecretId::new("mcp-env", "probe", "secret");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            store.set(&id, "v").await.unwrap();
            assert_eq!(store.get(&id).await.unwrap(), Some("v".to_string()));
            assert!(store.has(&id).await);
            store.delete(&id).await.unwrap();
            assert!(!store.has(&id).await);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_route_without_keyring_is_file() {
        let (handle, root) = temp_handle("route_file");
        let store = handle.route_with("mcp-env", false);
        // File-backed: entity-level ops are supported.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut map = HashMap::new();
            map.insert("K".to_string(), "v".to_string());
            store.set_all("e", &map).await.unwrap();
            assert!(store.has_entity("e").await);
            assert_eq!(store.get_all("e").await.unwrap()["K"], "v");
            store.delete_entity("e").await.unwrap();
            assert!(!store.has_entity("e").await);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_access_token_routes_to_memory() {
        let id = SecretId::new("mcp-oauth", "s", "access_token");
        let (handle, root) = temp_handle("access_token_mem");
        let store = handle.choose_with(&id, false);
        // Memory store has no per-entity map support.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            store.set(&id, "at").await.unwrap();
            assert_eq!(store.get(&id).await.unwrap(), Some("at".to_string()));
            assert!(store.has(&id).await);
            store.delete(&id).await.unwrap();
            assert!(!store.has(&id).await);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_channel_access_token_is_persistent() {
        // Channel access tokens are long-lived → they must NOT route to the
        // memory store (reserved for MCP OAuth short-lived access tokens).
        let id = SecretId::new("channel", "whatsapp", "access_token");
        let (handle, root) = temp_handle("channel_access_token");
        let store = handle.choose_with(&id, false);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut map = HashMap::new();
            map.insert("access_token".to_string(), "at".to_string());
            store.set_all("whatsapp", &map).await.unwrap();
            assert!(store.has_entity("whatsapp").await);
            assert_eq!(store.get_all("whatsapp").await.unwrap()["access_token"], "at");
            store.delete_entity("whatsapp").await.unwrap();
            assert!(!store.has_entity("whatsapp").await);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_llm_oauth_access_token_is_memory_only() {
        // Provider OAuth mirrors MCP: the access token is short-lived and must
        // not reach disk. Only the refresh token is persisted.
        let id = SecretId::new("llm-oauth", "grok", "access_token");
        let (handle, root) = temp_handle("llm_oauth_access_token");
        let store = handle.choose_with(&id, false);

        store.set(&id, "at").await.unwrap();
        assert_eq!(store.get(&id).await.unwrap().as_deref(), Some("at"));

        // A file backend would have written `llm-oauth/grok.toml` under the root.
        assert!(
            !root.join("llm-oauth").exists(),
            "an access token must not be written to the file store"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_llm_oauth_refresh_token_is_persistent() {
        // The long-lived half of the pair: it has to survive a restart, so it
        // deliberately does not take the memory route.
        let id = SecretId::new("llm-oauth", "grok", "refresh_token");
        let (handle, root) = temp_handle("llm_oauth_refresh_token");
        let store = handle.choose_with(&id, false);

        store.set(&id, "rt").await.unwrap();

        assert!(
            root.join("llm-oauth").join("grok.toml").exists(),
            "a refresh token must be persisted to the file store"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_channel_credential_store_first_then_legacy() {
        let (handle, root) = temp_handle("channel_credential");
        // No store entry → legacy plaintext is the fallback.
        let legacy = handle
            .resolve_channel_credential("probe-channel", "token", Some("legacy"))
            .await
            .unwrap();
        assert_eq!(legacy.as_ref().map(|v| v.as_str()), Some("legacy"));

        // Store entry takes precedence over legacy plaintext.
        let mut creds = HashMap::new();
        creds.insert("token".to_string(), "stored".to_string());
        handle
            .persist_channel_secrets("probe-channel", &creds)
            .await
            .unwrap();
        let stored = handle
            .resolve_channel_credential("probe-channel", "token", Some("legacy"))
            .await
            .unwrap();
        assert_eq!(stored.as_ref().map(|v| v.as_str()), Some("stored"));

        // After deletion the legacy fallback is used again.
        handle
            .route("channel")
            .delete(&SecretId::new("channel", "probe-channel", "token"))
            .await
            .unwrap();
        let back_to_legacy = handle
            .resolve_channel_credential("probe-channel", "token", Some("legacy"))
            .await
            .unwrap();
        assert_eq!(back_to_legacy.as_ref().map(|v| v.as_str()), Some("legacy"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_oauth_client_secret_store_first_then_legacy() {
        let (handle, root) = temp_handle("oauth_client_secret");
        // No store entry → legacy plaintext config is the fallback.
        let legacy = handle
            .resolve_oauth_client_secret("github", Some("legacy-secret"))
            .await
            .unwrap();
        assert_eq!(legacy.as_ref().map(|v| v.as_str()), Some("legacy-secret"));

        // Store entry takes precedence over legacy plaintext.
        handle
            .route("security")
            .set(&SecretId::new("security", "oauth-github", "client_secret"), "stored-secret")
            .await
            .unwrap();
        let stored = handle
            .resolve_oauth_client_secret("github", Some("legacy-secret"))
            .await
            .unwrap();
        assert_eq!(stored.as_ref().map(|v| v.as_str()), Some("stored-secret"));

        // After deletion the legacy fallback is used again.
        handle
            .route("security")
            .delete(&SecretId::new("security", "oauth-github", "client_secret"))
            .await
            .unwrap();
        let back_to_legacy = handle
            .resolve_oauth_client_secret("github", Some("legacy-secret"))
            .await
            .unwrap();
        assert_eq!(back_to_legacy.as_ref().map(|v| v.as_str()), Some("legacy-secret"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_handles_are_isolated() {
        // Two handles rooted at distinct directories must not observe each
        // other's secrets — proving the per-instance design (no process-global
        // store).
        let (handle_a, root_a) = temp_handle("isolated_a");
        let (handle_b, root_b) = temp_handle("isolated_b");

        let id = SecretId::new("llm", "anthropic", "api_key");
        handle_a.route("llm").set(&id, "secret-a").await.unwrap();

        assert_eq!(handle_a.route("llm").get(&id).await.unwrap(), Some("secret-a".to_string()));
        // B lives in a different root (and has a different key): nothing there.
        assert_eq!(handle_b.route("llm").get(&id).await.unwrap(), None);

        // B's write does not leak back into A.
        handle_b.route("llm").set(&id, "secret-b").await.unwrap();
        assert_eq!(handle_a.route("llm").get(&id).await.unwrap(), Some("secret-a".to_string()));
        assert_eq!(handle_b.route("llm").get(&id).await.unwrap(), Some("secret-b".to_string()));

        let _ = std::fs::remove_dir_all(&root_a);
        let _ = std::fs::remove_dir_all(&root_b);
    }

    #[tokio::test]
    async fn test_handle_roundtrip_preserves_key_semantics() {
        // A rooted handle round-trips a secret, encrypts it at rest, and a fresh
        // handle at the same root (same key file) reads it back. This pins the
        // default single-instance behaviour: 0600 encrypted file storage.
        let (handle, root) = temp_handle("roundtrip");
        let id = SecretId::new("llm", "openai", "api_key");
        handle.route("llm").set(&id, "sk-roundtrip").await.unwrap();
        assert_eq!(handle.route("llm").get(&id).await.unwrap(), Some("sk-roundtrip".to_string()));

        // On-disk value is encrypted (plaintext must not appear).
        let path = handle.file_store("llm").path_for("openai").unwrap();
        let on_disk = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!on_disk.contains("sk-roundtrip"));
        assert!(on_disk.contains("encrypted"));

        // The file store keeps owner-only (0600) permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&path)
                .await
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "secret files must be owner-only");
        }

        // A second handle at the same root uses the same persisted key.
        let reopened = SecretStoreHandle::with_root(root.clone()).unwrap();
        assert_eq!(reopened.route("llm").get(&id).await.unwrap(), Some("sk-roundtrip".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_secret_value_redacts_debug() {
        let value = SecretValue::new("super-secret");
        assert_eq!(value.as_str(), "super-secret");
        assert!(!value.is_empty());
        let debug = format!("{value:?}");
        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("REDACTED"));
        assert_eq!(value.into_inner(), "super-secret");
    }
}
