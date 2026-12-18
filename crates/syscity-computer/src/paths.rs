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
