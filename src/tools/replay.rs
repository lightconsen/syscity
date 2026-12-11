//! Tool-level record/replay, the other half of a deterministic eval.
//!
//! The LLM cassette (`crate::providers::replay`) makes the *model's* answers
//! reproducible. That is not enough for a faithful offline gate, because the
//! agent still **executes tools live** — a `web_search` hits the network (and
//! times out differently each run), a `shell` returns a different number. Those
//! outputs then flow into the next model request *and* into the trajectory the
//! LLM-judge grades, so a recorded cassette misses and the judge sees a
//! different trajectory than it recorded.
//!
//! This module records `(tool name, arguments) → result` and, under replay,
//! serves the recorded result instead of running the tool. With both halves
//! replayed the whole turn — model, tools, judge — is deterministic: same
//! requests, same tool outputs, same score, no network.
//!
//! ## Key
//!
//! A tool result is keyed by `(name, canonical args)`. The arguments come from
//! the model's tool call, which is itself replayed from the LLM cassette, so
//! they are byte-identical between record and replay — *except* for absolute
//! paths that point into the per-run eval workspace (a random temp dir). Those
//! are normalised out of the key (see [`tool_key`]) so a `file_write` recorded
//! under one temp root replays under another.
//!
//! ## Storage
//!
//! A sidecar `<cassette>.tools.json` next to the LLM cassette, so the two read
//! and commit together. Recording wraps the real dispatch; replay consults the
//! map first and only falls through to the live tool when the map has no entry
//! (which, during a replay run, is a miss reported as an error — the tool ran
//! somewhere the cassette did not capture).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One recorded tool outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedToolResult {
    /// Whether the tool succeeded.
    pub success: bool,
    /// Its output text.
    pub output: String,
    /// Its error text, if it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Its structured data, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// The tool cassette on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolCassette {
    #[serde(default = "tool_cassette_version")]
    pub version: u32,
    #[serde(default)]
    pub tools: HashMap<String, RecordedToolResult>,
}

fn tool_cassette_version() -> u32 {
    1
}

impl ToolCassette {
    fn load(path: &Path) -> crate::Result<Self> {
        if !path.exists() {
            return Ok(Self {
                version: tool_cassette_version(),
                tools: HashMap::new(),
            });
        }
        let text = std::fs::read_to_string(path).map_err(|e| {
            crate::error::SyscityError::Validation(format!(
                "tool replay: cannot read {}: {}",
                path.display(),
                e
            ))
        })?;
        let cassette: ToolCassette = serde_json::from_str(&text).map_err(|e| {
            crate::error::SyscityError::Validation(format!(
                "tool replay: {} is not valid JSON: {}",
                path.display(),
                e
            ))
        })?;
        if cassette.version != tool_cassette_version() {
            return Err(crate::error::SyscityError::Validation(format!(
                "tool replay: {} has version {}, expected {}",
                path.display(),
                cassette.version,
                tool_cassette_version()
            )));
        }
        Ok(cassette)
    }
}

/// A canonical key for a tool call: `(name, normalised args)`.
///
/// Absolute paths that live under a temp dir (the per-run eval workspace, whose
/// name is a fresh UUID each run) are collapsed to a placeholder, so the same
/// logical call keys the same across runs.
pub fn tool_key(name: &str, args: &Value) -> String {
    fn normalise(v: &Value) -> Value {
        match v {
            Value::String(s) if is_volatile_path(s) => Value::String("<path>".to_string()),
            Value::Array(a) => Value::Array(a.iter().map(normalise).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, v)| (k.clone(), normalise(v))).collect())
            }
            other => other.clone(),
        }
    }
    // `to_string` is deterministic for a value; the args come from the replayed
    // model call, so ordering is stable between record and replay.
    let args = serde_json::to_string(&normalise(args)).unwrap_or_default();
    format!("{name}\u{1}{args}")
}

/// Whether a string is an absolute path that varies between runs: anything
/// under the OS temp root. The eval workspace is a fresh temp dir each run, so
/// a `file_write` to `<tmp>/.../workspace/x.py` must key the same next run.
fn is_volatile_path(s: &str) -> bool {
    if !(s.starts_with('/') || s.contains(":\\")) {
        return false;
    }
    let tmp = std::env::temp_dir();
    let tmp_s = tmp.to_string_lossy();
    s.starts_with(tmp_s.as_ref()) || s.contains("syscity-eval-")
}

/// How the process should treat tool execution for this eval run.
enum Mode {
    /// Normal execution: run tools, record nothing.
    Off,
    /// Run tools and append each outcome to the sidecar cassette.
    Record(PathBuf),
    /// Serve recorded outcomes; a missing entry is an error.
    Replay(HashMap<String, RecordedToolResult>),
}

static MODE: OnceLock<RwLock<Mode>> = OnceLock::new();

fn mode() -> &'static RwLock<Mode> {
    MODE.get_or_init(|| RwLock::new(Mode::Off))
}

/// Install a replay map loaded from `llm_cassette_path`'s sidecar.
pub fn install_replay(llm_cassette_path: &Path) -> crate::Result<()> {
    let sidecar = tools_sidecar_path(llm_cassette_path);
    let cassette = ToolCassette::load(&sidecar)?;
    let n = cassette.tools.len();
    *mode().write().unwrap_or_else(|e| e.into_inner()) = Mode::Replay(cassette.tools);
    tracing::info!("eval tools: replaying {n} recorded tool result(s) from {}", sidecar.display());
    Ok(())
}

/// Install recording into `llm_cassette_path`'s sidecar.
pub fn install_record(llm_cassette_path: &Path) {
    let sidecar = tools_sidecar_path(llm_cassette_path);
    *mode().write().unwrap_or_else(|e| e.into_inner()) = Mode::Record(sidecar);
}

/// Clear any installed mode. Eval sets it once per process; tests that install
/// it must reset it so the process-global does not leak into sibling tests
/// (notably `record_failure`'s replay guard, which would then be inert).
pub fn reset() {
    *mode().write().unwrap_or_else(|e| e.into_inner()) = Mode::Off;
}

/// `<cassette>.tools.json` next to the LLM cassette.
fn tools_sidecar_path(llm: &Path) -> PathBuf {
    let mut s = llm.as_os_str().to_owned();
    // `release_gate.json` → `release_gate.tools.json`
    let p = PathBuf::from(s.clone());
    let stem = p
        .file_stem()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| "cassette".to_string());
    s = p
        .with_file_name(format!("{stem}.tools.json"))
        .into_os_string();
    PathBuf::from(s)
}

/// Whether a replay cassette is active.
///
/// A cassette miss is an *eval* signal ("this call was not recorded"), not a
/// sign the tool is unhealthy. During replay the circuit breaker must not be
/// driven by these — otherwise a missing `web_fetch` entry trips the breaker,
/// the tool drops out of the advertised list, and every subsequent request
/// differs from the recording by its whole tool section. `record_failure` /
/// `reset_failure` consult this and do nothing while replaying.
pub fn is_replaying() -> bool {
    matches!(&*mode().read().unwrap_or_else(|e| e.into_inner()), Mode::Replay(_))
}

/// Look up a recorded result for a replaying tool call.
///
/// - `Mode::Replay` + hit → `Some(Ok(result))`.
/// - `Mode::Replay` + miss → `Some(Err(...))`: the tool ran somewhere the
///   cassette did not capture, reported loudly rather than reaching the network.
/// - `Record` / `Off` → `None` (run the tool for real).
pub fn replay_lookup(name: &str, args: &Value) -> Option<crate::Result<RecordedToolResult>> {
    let guard = mode().read().unwrap_or_else(|e| e.into_inner());
    match &*guard {
        Mode::Replay(map) => Some(lookup(map, name, args)),
        _ => None,
    }
}

/// The pure lookup: `Ok` on a hit, a named `Err` on a miss. Kept separate from
/// the global so it is testable without installing process state.
fn lookup(
    map: &HashMap<String, RecordedToolResult>,
    name: &str,
    args: &Value,
) -> crate::Result<RecordedToolResult> {
    match map.get(&tool_key(name, args)) {
        Some(r) => Ok(r.clone()),
        None => Err(crate::error::SyscityError::Validation(format!(
            "tool replay: no recorded result for '{name}' (args keyed, path-normalised). \
             The tool ran somewhere the cassette did not capture — re-record it."
        ))),
    }
}

/// Record a tool outcome (no-op unless in `Record` mode).
pub fn record_result(name: &str, args: &Value, result: &RecordedToolResult) {
    let guard = mode().read().unwrap_or_else(|e| e.into_inner());
    let Mode::Record(path) = &*guard else {
        return;
    };
    let path = path.clone();
    drop(guard);

    let mut cassette = ToolCassette::load(&path).unwrap_or_default();
    if cassette.version == 0 {
        cassette.version = tool_cassette_version();
    }
    cassette.tools.insert(tool_key(name, args), result.clone());
    if let Ok(json) = serde_json::to_string_pretty(&cassette) {
        if let Err(e) = std::fs::write(&path, json) {
            tracing::warn!("tool replay: failed to write {}: {}", path.display(), e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volatile_temp_paths_key_the_same() {
        let tmp = std::env::temp_dir().join("syscity-eval-abc123/workspace/x.py");
        let a = serde_json::json!({ "path": tmp.to_string_lossy() });
        let b = serde_json::json!({ "path": "/tmp/syscity-eval-zzz999/workspace/x.py" });
        assert_eq!(tool_key("file_write", &a), tool_key("file_write", &b));
    }

    #[test]
    fn stable_args_key_differently_per_tool_and_arg() {
        let a = serde_json::json!({ "query": "nobel 2025" });
        assert_eq!(tool_key("web_search", &a), tool_key("web_search", &a));
        assert_ne!(tool_key("web_search", &a), tool_key("grep", &a));
        assert_ne!(
            tool_key("web_search", &a),
            tool_key("web_search", &serde_json::json!({ "query": "nobel 2024" }))
        );
    }

    // No `install_*`: the mode is a process global, and leaving it in `Replay`
    // would make `record_failure`'s replay guard inert for sibling tests (the
    // breaker tests stop tripping). This exercises the file round-trip and the
    // pure `lookup` directly, so it never touches the global.
    #[test]
    fn a_saved_and_reloaded_cassette_round_trips() {
        let dir = tempfile::TempDir::new().unwrap();
        let llm = dir.path().join("suite.json");
        let sidecar = tools_sidecar_path(&llm);
        let mut cassette = ToolCassette::default();
        cassette.version = tool_cassette_version();
        cassette.tools.insert(
            tool_key("shell", &serde_json::json!({ "command": "uname -a" })),
            RecordedToolResult {
                success: true,
                output: "Linux".into(),
                error: None,
                data: None,
            },
        );
        std::fs::write(&sidecar, serde_json::to_string(&cassette).unwrap()).unwrap();

        let loaded = ToolCassette::load(&sidecar).unwrap();
        let hit =
            lookup(&loaded.tools, "shell", &serde_json::json!({ "command": "uname -a" })).unwrap();
        assert_eq!(hit.output, "Linux");
        // A different call misses loudly.
        assert!(
            lookup(&loaded.tools, "shell", &serde_json::json!({ "command": "rm -rf /" })).is_err()
        );
    }
}
