//! Small filesystem/time helpers used by driver adapters.

use std::path::PathBuf;

/// Base directory for workspace data, matching the root crate's default layout.
///
/// Honours `SYSCITY_HOME` so hermetic test and service roots keep their
/// screenshots inside the configured root.
pub fn workspace_data_dir() -> PathBuf {
    let base = match std::env::var_os("SYSCITY_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".syscity"),
    };
    base.join("workspace")
}

/// Millisecond UNIX timestamp for human-readable, sortable filenames.
pub fn ms_timestamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Filesystem roots needed by adapters that write temporary capture files or
/// place recording videos.
pub trait WorkspacePaths: Send + Sync {
    /// Directory staging workspace files under.
    fn workspace_data_dir(&self) -> PathBuf;
    /// Directory holding generated artifacts.
    fn artifacts_dir(&self) -> PathBuf;
    /// Directory holding computer-run checkpoints.
    fn computer_runs_dir(&self) -> PathBuf;
}

impl WorkspacePaths for PathBuf {
    fn workspace_data_dir(&self) -> PathBuf {
        self.clone()
    }

    fn artifacts_dir(&self) -> PathBuf {
        self.join("artifacts")
    }

    fn computer_runs_dir(&self) -> PathBuf {
        self.join("computer-runs")
    }
}

impl<T: WorkspacePaths + ?Sized> WorkspacePaths for std::sync::Arc<T> {
    fn workspace_data_dir(&self) -> PathBuf {
        (**self).workspace_data_dir()
    }

    fn artifacts_dir(&self) -> PathBuf {
        (**self).artifacts_dir()
    }

    fn computer_runs_dir(&self) -> PathBuf {
        (**self).computer_runs_dir()
    }
}

/// Status of a workflow recording, needed by the video supervisor to stop when
/// the recording ends.
pub trait RecordingSession: Send + Sync {
    /// Id of the recording in progress, or `None` once it has stopped.
    fn session_id(&self) -> Option<u64>;
}

/// Fallback computer-runs directory when a store was built without explicit
/// layout paths (honours `SYSCITY_HOME`).
pub fn default_computer_runs_dir() -> PathBuf {
    let base = match std::env::var_os("SYSCITY_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".syscity"),
    };
    base.join("computer-runs")
}

/// Default directory for downloaded vision models (`<base>/models/vision`).
pub fn default_vision_model_dir() -> PathBuf {
    let base = match std::env::var_os("SYSCITY_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".syscity"),
    };
    base.join("models").join("vision")
}

/// Directory for cross-process target lock files.
pub fn lock_dir() -> PathBuf {
    lock_root_override().unwrap_or_else(|| default_data_dir().join("locks"))
}

fn default_data_dir() -> PathBuf {
    match std::env::var_os("SYSCITY_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value).join("data"),
        _ => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".syscity")
            .join("data"),
    }
}

fn lock_root_override() -> Option<PathBuf> {
    LOCK_ROOT.get().cloned()
}

static LOCK_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Override the lock directory (the embedding app's installed layout root).
pub fn set_lock_root(dir: PathBuf) -> bool {
    LOCK_ROOT.set(dir).is_ok()
}

static MEMORY_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Remember the embedding app's memory directory for mobile app knowledge.
pub fn set_installed_memory_dir(dir: PathBuf) -> bool {
    MEMORY_DIR.set(dir).is_ok()
}

/// Installed memory directory, when the embedding host supplied one.
pub fn installed_memory_dir() -> Option<PathBuf> {
    MEMORY_DIR.get().cloned()
}
