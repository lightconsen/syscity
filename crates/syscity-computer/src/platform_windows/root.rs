//! Window/process identities and opaque root tokens.
//!
//! The model may name a window only through an opaque, process-local token.
//! A raw HWND is a reused integer, not an identity: the same numeric handle
//! can belong to a different process after a window is recreated. A
//! [`WindowIdentity`] therefore binds HWND + PID + process creation time, and
//! the registry hands out a token derived from all three. Reusing a stale
//! token after the process restarted or the HWND was reused resolves to a new
//! identity, which the preflight rejects as stale rather than aiming at
//! whatever now occupies the old rectangle.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{PreflightRefusal, PreflightRefusalCode, Rect};

/// A raw OS window handle plus the process and creation generation it belongs
/// to. Never serialized directly as a handle; only used to derive a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct WindowIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub process_generation: u64,
}

impl WindowIdentity {
    pub fn new(hwnd: u64, pid: u32, process_generation: u64) -> Self {
        Self { hwnd, pid, process_generation }
    }

    /// Whether this describes the same window and process lifetime.
    pub fn is_same_lifetime(&self, other: &Self) -> bool {
        self.hwnd == other.hwnd
            && self.pid == other.pid
            && self.process_generation == other.process_generation
    }
}

/// An opaque, model-facing root token. Serialized as a string and never
/// interpreted as a pointer or used to index memory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OpaqueRootToken(String);

impl OpaqueRootToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Display for OpaqueRootToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Mints opaque tokens for root observations. The salt is process-local so a
/// token from an earlier run or another process cannot collide semantically.
#[derive(Debug, Clone)]
pub struct RootTokenFactory {
    salt: String,
    window_counter: u64,
    root_counter: u64,
}

impl RootTokenFactory {
    pub fn new(salt: impl Into<String>) -> Self {
        Self {
            salt: salt.into(),
            window_counter: 0,
            root_counter: 0,
        }
    }

    pub fn window(&mut self, identity: &WindowIdentity, generation: u64) -> OpaqueRootToken {
        self.window_counter = self.window_counter.saturating_add(1);
        self.digest(&format!(
            "window:{}:{}:{}:{}",
            identity.hwnd, identity.pid, identity.process_generation, generation
        ))
    }

    pub fn root(&mut self, kind: &str, key: &str) -> OpaqueRootToken {
        self.root_counter = self.root_counter.saturating_add(1);
        self.digest(&format!("root:{kind}:{key}:{}", self.root_counter))
    }

    fn digest(&self, material: &str) -> OpaqueRootToken {
        let mut hasher = Sha256::new();
        hasher.update(self.salt.as_bytes());
        hasher.update(b"\0");
        hasher.update(material.as_bytes());
        let digest = hasher.finalize();
        let hex = hex::encode(&digest[..12]);
        OpaqueRootToken(format!("wrt_{hex}"))
    }
}

impl Default for RootTokenFactory {
    fn default() -> Self {
        let salt = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        Self::new(salt)
    }
}

/// A window as observed at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowObservation {
    pub identity: WindowIdentity,
    pub title: String,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub foreground: bool,
    pub focused: bool,
    pub display_id: Option<String>,
}

/// A registered window root with opaque token and lifecycle generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowDescriptor {
    pub token: OpaqueRootToken,
    pub identity: WindowIdentity,
    pub generation: u64,
    pub title: String,
    pub bounds: Rect,
    pub visible: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub foreground: bool,
    pub focused: bool,
    pub display_id: Option<String>,
}

impl WindowDescriptor {
    /// The public binding fields for an observation.
    pub fn window_token(&self) -> String {
        self.token.as_str().to_string()
    }

    pub fn bounds_changed_from(&self, bounds: &Rect) -> bool {
        self.bounds != *bounds
    }
}

/// Tracks window roots across observations, preserving a token for one
/// identity lifetime and bumping the generation whenever the identity changes.
#[derive(Debug, Default)]
pub struct RootRegistry {
    tokens: RootTokenFactory,
    by_identity: HashMap<WindowIdentity, (OpaqueRootToken, u64)>,
    windows: HashMap<String, WindowDescriptor>,
    generation: u64,
}

impl RootRegistry {
    pub fn new(tokens: RootTokenFactory) -> Self {
        Self {
            tokens,
            by_identity: HashMap::new(),
            windows: HashMap::new(),
            generation: 0,
        }
    }

    /// Register or update one observed window.
    pub fn observe(&mut self, observation: WindowObservation) -> WindowDescriptor {
        let (token, generation) = match self.by_identity.get(&observation.identity) {
            Some((token, generation)) => (token.clone(), *generation),
            None => {
                self.generation = self.generation.saturating_add(1);
                let generation = self.generation;
                let token = self.tokens.window(&observation.identity, generation);
                self.by_identity
                    .insert(observation.identity, (token.clone(), generation));
                (token, generation)
            }
        };
        let descriptor = WindowDescriptor {
            token,
            identity: observation.identity,
            generation,
            title: observation.title,
            bounds: observation.bounds,
            visible: observation.visible,
            minimized: observation.minimized,
            maximized: observation.maximized,
            foreground: observation.foreground,
            focused: observation.focused,
            display_id: observation.display_id,
        };
        self.windows
            .insert(descriptor.token.as_str().to_string(), descriptor.clone());
        descriptor
    }

    /// Remove windows not present in the current observation list and forget
    /// their token mapping so a later HWND reuse always mints a new identity.
    pub fn retain_identities(&mut self, live: &[WindowIdentity]) {
        self.by_identity
            .retain(|identity, _| live.contains(identity));
        self.windows
            .retain(|_, descriptor| live.contains(&descriptor.identity));
    }

    pub fn get(&self, token: &str) -> Option<&WindowDescriptor> {
        self.windows.get(token)
    }

    /// Validate that a previously issued window token still describes the
    /// same window lifetime and geometry.
    #[allow(clippy::result_large_err)]
    pub fn validate(
        &self,
        token: &str,
        generation: Option<u64>,
        live: &WindowObservation,
    ) -> Result<&WindowDescriptor, PreflightRefusal> {
        let descriptor = self.get(token).ok_or_else(|| {
            PreflightRefusal::new(
                PreflightRefusalCode::StaleObservation,
                format!("window token {token} is no longer a registered root"),
            )
        })?;
        if generation.is_some_and(|g| g != descriptor.generation) {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::StaleObservation,
                "window generation changed since the observation",
            ));
        }
        if !descriptor.identity.is_same_lifetime(&live.identity) {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::StaleObservation,
                "window handle now belongs to a different process generation",
            ));
        }
        if descriptor.bounds != live.bounds {
            return Err(PreflightRefusal::new(
                PreflightRefusalCode::GeometryChanged,
                format!("window bounds changed from {:?} to {:?}", descriptor.bounds, live.bounds),
            ));
        }
        Ok(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(hwnd: u64, pid: u32, generation: u64, bounds: Rect) -> WindowObservation {
        WindowObservation {
            identity: WindowIdentity::new(hwnd, pid, generation),
            title: "Demo".to_string(),
            bounds,
            visible: true,
            minimized: false,
            maximized: false,
            foreground: true,
            focused: true,
            display_id: Some("display-0".to_string()),
        }
    }

    #[test]
    fn token_is_opaque_and_stable_for_one_lifetime() {
        let mut registry = RootRegistry::new(RootTokenFactory::new("test-salt"));
        let bounds = Rect::new(10, 20, 300, 200);
        let first = registry.observe(obs(42, 100, 7, bounds));
        let second = registry.observe(obs(42, 100, 7, bounds));
        assert_eq!(first.token, second.token);
        assert_eq!(first.generation, second.generation);
        assert!(first.token.as_str().starts_with("wrt_"));
        assert!(!first.token.as_str().contains("42"));
    }

    #[test]
    fn hwnd_reuse_across_process_generation_mints_a_new_token() {
        let mut registry = RootRegistry::new(RootTokenFactory::new("test-salt"));
        let bounds = Rect::new(0, 0, 100, 100);
        let old = registry.observe(obs(42, 100, 1, bounds));
        let new = registry.observe(obs(42, 200, 2, bounds));
        assert_ne!(old.token, new.token);
        assert_ne!(old.generation, new.generation);
        // A stale identity must not validate against the new observation.
        let live = obs(42, 200, 2, bounds);
        let err = registry
            .validate(old.token.as_str(), Some(old.generation), &live)
            .expect_err("stale identity validated");
        assert_eq!(err.code, PreflightRefusalCode::StaleObservation);
    }

    #[test]
    fn geometry_change_is_rejected_as_geometry_changed() {
        let mut registry = RootRegistry::new(RootTokenFactory::new("test-salt"));
        let first = registry.observe(obs(7, 11, 1, Rect::new(0, 0, 100, 100)));
        let moved = obs(7, 11, 1, Rect::new(50, 50, 100, 100));
        let err = registry
            .validate(first.token.as_str(), Some(first.generation), &moved)
            .expect_err("moved window validated");
        assert_eq!(err.code, PreflightRefusalCode::GeometryChanged);
    }

    #[test]
    fn unknown_token_is_stale_not_a_guess() {
        let registry = RootRegistry::new(RootTokenFactory::new("s"));
        let live = obs(1, 2, 3, Rect::new(0, 0, 10, 10));
        let err = registry
            .validate("wrt_missing", None, &live)
            .expect_err("unknown token validated");
        assert_eq!(err.code, PreflightRefusalCode::StaleObservation);
    }
}
