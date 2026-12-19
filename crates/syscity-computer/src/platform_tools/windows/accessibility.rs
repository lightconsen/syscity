//! Windows Accessibility tool — query UI trees via the native UIA engine by
//! default, with the legacy PowerShell + .NET `UIAutomationClient` path behind
//! the explicit rollback switch.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tokio::process::Command;
use tokio::time::{timeout, Duration};
use tracing::{info, warn};

#[cfg(any(target_os = "windows", test))]
use crate::element_index::ActionTarget;
#[cfg(target_os = "windows")]
use crate::element_index::SnapshotCache;
use crate::platform_tools::{create_schema, Tool, ToolContext, ToolExecutionResult};
#[cfg(any(target_os = "windows", test))]
use crate::types::UiElement as NativeUiElement;

#[cfg(target_os = "windows")]
type NativeSnapshotMetaMap = std::sync::Mutex<Vec<(u64, Option<String>)>>;

/// Description of a UI element on Windows.
#[derive(Debug, Clone, Serialize)]
pub struct UiElement {
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub enabled: Option<bool>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// UIA `AutomationId`, when the application publishes one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    /// The control patterns the element supports (`Invoke`, `Value`, …).
    /// `None` when the read did not say; `Some([])` when it said "none".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    /// Whether the element holds keyboard focus. `None` when the read did not
    /// say; it decides where a bare `type` / `key_press` lands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    /// How many children UIA reported. A count larger than `children.len()`
    /// means the depth limit cut the walk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children_count: Option<u32>,
    /// Whether the depth limit stopped this node's walk with children unread.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub children: Vec<UiElement>,
}

/// Result of an accessibility query.
#[derive(Debug, Clone, Serialize)]
pub struct AccessibilityResult {
    pub success: bool,
    pub app: Option<String>,
    pub elements: Vec<UiElement>,
    pub raw_output: Option<String>,
    pub error: Option<String>,
}

/// Query the Windows accessibility tree using UIAutomation.
///
/// This tool requires PowerShell and the .NET Framework (both present
/// on standard Windows desktops).  On Windows Server Core or stripped
/// builds the UIAutomationClient assembly may be missing — the tool
/// degrades gracefully with an explanatory error.
#[derive(Debug)]
pub struct WindowsAccessibilityTool;

impl Default for WindowsAccessibilityTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsAccessibilityTool {
    pub fn new() -> Self {
        Self
    }

    #[cfg(target_os = "windows")]
    fn native_snapshots() -> &'static SnapshotCache {
        static SNAPSHOTS: std::sync::OnceLock<SnapshotCache> = std::sync::OnceLock::new();
        SNAPSHOTS.get_or_init(|| SnapshotCache::new(8))
    }

    #[cfg(target_os = "windows")]
    fn native_snapshot_meta() -> &'static NativeSnapshotMetaMap {
        static META: std::sync::OnceLock<NativeSnapshotMetaMap> = std::sync::OnceLock::new();
        META.get_or_init(|| std::sync::Mutex::new(Vec::new()))
    }

    #[cfg(target_os = "windows")]
    fn remember_native_snapshot(id: u64, app_query: Option<String>) {
        if let Ok(mut guard) = Self::native_snapshot_meta().lock() {
            guard.retain(|(entry_id, _)| *entry_id != id);
            guard.push((id, app_query));
            while guard.len() > 8 {
                guard.remove(0);
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn native_snapshot_query(id: u64) -> Option<Option<String>> {
        Self::native_snapshot_meta().lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|(entry_id, _)| *entry_id == id)
                .map(|(_, query)| query.clone())
        })
    }

    #[cfg(any(target_os = "windows", test))]
    fn local_element_from_native(element: &NativeUiElement) -> UiElement {
        let bounds = element.bounds;
        UiElement {
            role: element.role.clone(),
            name: element.label.clone().unwrap_or_default(),
            value: element.value.clone(),
            enabled: element.enabled.known(),
            x: bounds.map(|b| b.x).unwrap_or(0),
            y: bounds.map(|b| b.y).unwrap_or(0),
            width: bounds
                .map(|b| i32::try_from(b.width).unwrap_or(i32::MAX))
                .unwrap_or(0),
            height: bounds
                .map(|b| i32::try_from(b.height).unwrap_or(i32::MAX))
                .unwrap_or(0),
            identifier: None,
            actions: element.actions.clone(),
            focused: element.focused.known(),
            children_count: element.children_count,
            truncated: element.truncated,
            children: element
                .children
                .iter()
                .map(Self::local_element_from_native)
                .collect(),
        }
    }

    fn attach_ui_diagnostics(
        value: &mut Value,
        backend: &str,
        generation: u64,
        truncated: bool,
        snapshot_id: Option<u64>,
    ) {
        if let Some(object) = value.as_object_mut() {
            object.insert("backend".to_string(), serde_json::json!(backend));
            object.insert("generation".to_string(), serde_json::json!(generation));
            object.insert("truncated".to_string(), serde_json::json!(truncated));
            if let Some(id) = snapshot_id {
                object.insert("snapshot_id".to_string(), serde_json::json!(id));
            }
        }
    }

    fn attach_local_ui_diagnostics(value: &mut Value, backend: &str, elements: &[UiElement]) {
        let truncated = Self::local_tree_truncated(elements);
        Self::attach_ui_diagnostics(value, backend, 0, truncated, None);
        if let Some(object) = value.as_object_mut() {
            object.insert("generation".to_string(), Value::Null);
        }
    }

    fn local_tree_truncated(elements: &[UiElement]) -> bool {
        elements
            .iter()
            .any(|element| element.truncated || Self::local_tree_truncated(&element.children))
    }

    /// Resolve an action path against the tool's cached native snapshot.
    ///
    /// A path with no snapshot, no native token, an app mismatch, or an
    /// out-of-range index is refused as stale rather than guessed from geometry.
    #[cfg(any(target_os = "windows", test))]
    fn resolve_native_action_target(
        snapshot: &crate::element_index::UiSnapshot,
        path: &[usize],
        requested_app: Option<&str>,
        recorded_query: Option<Option<&str>>,
    ) -> std::result::Result<ActionTarget, String> {
        if let Some(app) = requested_app.map(str::trim).filter(|app| !app.is_empty()) {
            let matches = match recorded_query {
                Some(Some(query)) => query.trim().eq_ignore_ascii_case(app),
                Some(None) => false,
                None => snapshot.app.as_deref().is_some_and(|name| {
                    let name = name.to_ascii_lowercase();
                    let app = app.to_ascii_lowercase();
                    name == app || name.contains(&app) || app.contains(&name)
                }),
            };
            if !matches {
                return Err(format!(
                    "current native UI snapshot does not match app {app:?}; re-read the tree"
                ));
            }
        }
        let element = crate::element_index::find_by_path(&snapshot.roots, path).ok_or_else(
            || {
                format!(
                    "element path {path:?} is not in the current native UI snapshot; re-read the tree"
                )
            },
        )?;
        if !element.id.starts_with("uat_") {
            return Err(format!(
                "element at path {path:?} has no native UIA token; re-read the tree"
            ));
        }
        snapshot.resolve_id(&element.id).ok_or_else(|| {
            format!("native UIA element token {} is stale; re-read the tree", element.id)
        })
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_result_label(action: &str, native_data: Option<&Value>) -> &'static str {
        match action {
            "focus" => "focused",
            "set_value" => "value_set",
            "press" => match native_data
                .and_then(|data| data.get("pattern"))
                .and_then(Value::as_str)
            {
                Some("toggle") => "toggled",
                Some("selection_item") => "selected",
                Some("expand_collapse") => "expanded",
                _ => "invoked",
            },
            _ => "done",
        }
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_action_success_result(
        action: &str,
        path: &[usize],
        result: crate::ActionResult,
        backend: &str,
        generation: u64,
    ) -> ToolExecutionResult {
        let label = Self::native_result_label(action, result.data.as_ref());
        let mut data = serde_json::Map::new();
        data.insert("success".to_string(), serde_json::json!(result.success));
        data.insert("action".to_string(), serde_json::json!(action));
        data.insert("path".to_string(), serde_json::json!(path));
        data.insert("backend".to_string(), serde_json::json!(backend));
        data.insert("generation".to_string(), serde_json::json!(generation));
        if result.success {
            data.insert("result".to_string(), serde_json::json!(label));
        } else {
            data.insert("error".to_string(), serde_json::json!(result.message));
        }
        if let Some(evidence) = &result.evidence {
            data.insert(
                "evidence".to_string(),
                serde_json::to_value(evidence).unwrap_or(Value::Null),
            );
        }
        if let Some(Value::Object(native)) = &result.data {
            for (key, value) in native {
                if key != "action" {
                    data.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        if result.success {
            ToolExecutionResult::success("ok").with_data(Value::Object(data))
        } else {
            ToolExecutionResult::error(result.message).with_data(Value::Object(data))
        }
    }

    /// A snapshot/path/token mismatch is a stale observation: the caller must
    /// re-read the tree and act on a fresh native token.
    #[cfg(any(target_os = "windows", test))]
    fn native_snapshot_refusal(detail: impl Into<String>) -> crate::PreflightRefusal {
        crate::PreflightRefusal::new(crate::PreflightRefusalCode::StaleObservation, detail)
            .with_recovery("re-read the accessibility tree, then act on its native element token")
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_action_error_result(
        action: &str,
        path: &[usize],
        error: impl Into<String>,
        backend: &str,
        generation: u64,
        refusal: Option<&crate::PreflightRefusal>,
    ) -> ToolExecutionResult {
        let error = error.into();
        let mut data = serde_json::Map::new();
        data.insert("success".to_string(), serde_json::json!(false));
        data.insert("action".to_string(), serde_json::json!(action));
        data.insert("path".to_string(), serde_json::json!(path));
        data.insert("backend".to_string(), serde_json::json!(backend));
        data.insert("generation".to_string(), serde_json::json!(generation));
        data.insert("error".to_string(), serde_json::json!(error));
        let mut evidence =
            crate::ActionEvidence::new(crate::Rung::AxAction, crate::ActionEffect::Refused)
                .with_delivery(crate::DeliveryDisposition::NotDelivered)
                .with_native_backend(backend.to_string());
        if let Some(refusal) = refusal {
            evidence = evidence
                .with_recovery(refusal.recovery.clone())
                .with_preflight_refusal(refusal.clone());
            data.insert(
                "refusal".to_string(),
                serde_json::json!({
                    "code": refusal.code.as_str(),
                    "detail": refusal.detail,
                    "recovery": refusal.recovery,
                }),
            );
        }
        data.insert("evidence".to_string(), serde_json::to_value(&evidence).unwrap_or(Value::Null));
        ToolExecutionResult::error(error).with_data(Value::Object(data))
    }

    #[cfg(target_os = "windows")]
    fn native_backend_label(runtime: &crate::platform_windows::runtime::NativeRuntime) -> String {
        format!("uia:{}", runtime.uia_backend_name())
    }

    #[cfg(target_os = "windows")]
    fn native_tree_fallback_eligible(error: &crate::ComputerError) -> bool {
        match error {
            crate::ComputerError::NoDisplay | crate::ComputerError::UnsupportedPlatform(_) => true,
            crate::ComputerError::ToolFailed(message) => {
                message.contains("physical display geometry is unavailable")
            }
            _ => false,
        }
    }

    #[cfg(target_os = "windows")]
    async fn try_native_tree(&self, args: &Value) -> Option<crate::Result<ToolExecutionResult>> {
        let switches = crate::platform_windows::env::WindowsNativeSwitches::from_env();
        if !switches.native_uia {
            return None;
        }
        let runtime = match crate::platform_windows::runtime::shared_windows_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                warn!(
                    "Native Windows UIA runtime unavailable ({error}); falling back to legacy PowerShell accessibility"
                );
                return None;
            }
        };
        let max_depth = args["max_depth"]
            .as_u64()
            .map(|d| d.clamp(1, 16) as usize)
            .unwrap_or(3);
        let limits = crate::platform_windows::uia::TreeLimits {
            max_depth,
            ..crate::platform_windows::uia::TreeLimits::default()
        };
        let snapshots = Self::native_snapshots();
        let app_query = args["app"]
            .as_str()
            .map(str::trim)
            .filter(|app| !app.is_empty());
        let roots = match runtime
            .read_tree_limited(app_query, snapshots, limits)
            .await
        {
            Ok(roots) => roots,
            Err(error) if Self::native_tree_fallback_eligible(&error) => {
                warn!(
                    "Native Windows UIA unavailable ({}); falling back to legacy PowerShell accessibility",
                    error
                );
                return None;
            }
            Err(error) => {
                let backend = Self::native_backend_label(&runtime);
                let generation = runtime.uia_generation();
                let message = error.to_string();
                let result = AccessibilityResult {
                    success: false,
                    app: None,
                    elements: Vec::new(),
                    raw_output: None,
                    error: Some(message.clone()),
                };
                let mut data = serde_json::to_value(&result)
                    .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
                Self::attach_ui_diagnostics(&mut data, &backend, generation, false, None);
                return Some(Ok(ToolExecutionResult::error(message).with_data(data)));
            }
        };
        let truncated = !roots.is_empty() && !NativeUiElement::tree_is_complete(&roots);
        let elements: Vec<UiElement> = roots.iter().map(Self::local_element_from_native).collect();
        let snapshot = snapshots.latest().await;
        let snapshot_id = snapshot.as_ref().map(|s| s.id);
        if let Some(id) = snapshot_id {
            Self::remember_native_snapshot(id, app_query.map(String::from));
        }
        let result = AccessibilityResult {
            success: true,
            app: snapshot.and_then(|s| s.app),
            elements,
            raw_output: None,
            error: None,
        };
        let json = match serde_json::to_string_pretty(&result) {
            Ok(json) => json,
            Err(e) => return Some(Err(crate::ComputerError::from(e))),
        };
        let backend = Self::native_backend_label(&runtime);
        let generation = runtime.uia_generation();
        let mut data =
            serde_json::to_value(&result).unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
        Self::attach_ui_diagnostics(&mut data, &backend, generation, truncated, snapshot_id);
        Some(Ok(ToolExecutionResult::success(json).with_data(data)))
    }

    #[cfg(target_os = "windows")]
    async fn try_native_action(
        &self,
        action: &str,
        args: &Value,
    ) -> Option<crate::Result<ToolExecutionResult>> {
        let switches = crate::platform_windows::env::WindowsNativeSwitches::from_env();
        if !switches.native_uia {
            return None;
        }
        let Some(path) = args["path"].as_array().and_then(|values| {
            values
                .iter()
                .map(|v| v.as_u64().map(|n| n as usize))
                .collect::<Option<Vec<_>>>()
        }) else {
            return Some(Ok(ToolExecutionResult::error(
                "an accessibility action needs a child-index `path`",
            )));
        };
        let ax_action = match action {
            "press" => crate::types::AxAction::Press,
            "focus" => crate::types::AxAction::Focus,
            "set_value" => {
                let value = match args.get("value") {
                    Some(Value::String(value)) => value.clone(),
                    None => String::new(),
                    Some(_) => {
                        return Some(Ok(ToolExecutionResult::error(
                            "set_value expects a string `value`",
                        )));
                    }
                };
                crate::types::AxAction::SetValue { value }
            }
            _ => {
                return Some(Ok(ToolExecutionResult::error(format!(
                    "unsupported accessibility action '{action}'"
                ))));
            }
        };
        let runtime = match crate::platform_windows::runtime::shared_windows_runtime() {
            Ok(runtime) => runtime,
            Err(error) => {
                warn!(
                    "Native Windows UIA runtime unavailable ({error}); falling back to legacy PowerShell accessibility"
                );
                return None;
            }
        };
        let snapshots = Self::native_snapshots();
        let backend = Self::native_backend_label(&runtime);
        let generation = runtime.uia_generation();
        let Some(snapshot) = snapshots.latest().await else {
            let refusal = Self::native_snapshot_refusal(
                "no cached native accessibility snapshot; read the tree before acting",
            );
            return Some(Ok(Self::native_action_error_result(
                action,
                &path,
                refusal.detail.clone(),
                &backend,
                generation,
                Some(&refusal),
            )));
        };
        let recorded = Self::native_snapshot_query(snapshot.id);
        let recorded_query = recorded.as_ref().map(|query| query.as_deref());
        let target = match Self::resolve_native_action_target(
            &snapshot,
            &path,
            args["app"].as_str(),
            recorded_query,
        ) {
            Ok(target) => target,
            Err(error) => {
                let refusal = Self::native_snapshot_refusal(error.clone());
                return Some(Ok(Self::native_action_error_result(
                    action,
                    &path,
                    error,
                    &backend,
                    generation,
                    Some(&refusal),
                )));
            }
        };
        let token = target
            .element
            .as_ref()
            .map(|element| element.id.clone())
            .unwrap_or_default();
        let mut preflight = crate::types::PreflightRequest::new(ax_action.as_str());
        preflight.target_token = Some(token.clone());
        if let Some(element) = target.element.as_ref() {
            preflight.target_role = Some(element.role.clone());
            preflight.target_label = element.label.clone();
            preflight.target_bounds = element.bounds;
            preflight.target_point = element.center;
        }
        preflight.sensitive = runtime.target_is_protected(Some(&target));
        if let crate::types::PreflightVerdict::Refuse(refusal) = runtime.preflight(&preflight) {
            let message = format!(
                "refused: {}: {} — {}",
                refusal.code.as_str(),
                refusal.detail,
                refusal.recovery
            );
            return Some(Ok(Self::native_action_error_result(
                action,
                &path,
                message,
                &backend,
                runtime.uia_generation(),
                Some(&refusal),
            )));
        }
        let result = match runtime.perform_ax_action(&target, ax_action) {
            Ok(result) => result,
            Err(error) => {
                return Some(Ok(Self::native_action_error_result(
                    action,
                    &path,
                    error.to_string(),
                    &backend,
                    runtime.uia_generation(),
                    None,
                )));
            }
        };
        Some(Ok(Self::native_action_success_result(
            action,
            &path,
            result,
            &backend,
            runtime.uia_generation(),
        )))
    }

    /// Build a PowerShell script that traverses the foreground window.
    ///
    /// `app` narrows the root to a named window; when it is absent the script
    /// keeps today's rule (the first window with a native handle). `max_depth`
    /// is threaded through instead of being frozen at 3, so a caller asking
    /// for a deeper tree gets one rather than a silently shallow read.
    fn build_ui_tree_script(app: Option<&str>, max_depth: u32) -> String {
        // A template rather than a `format!` string: the PowerShell bodies are
        // full of `{ ... }` script blocks that formatting would misread.
        let app = app.unwrap_or("").replace('\'', "''");
        r#"
Add-Type -AssemblyName UIAutomationClient -ErrorAction Stop
$MaxDepth = __MAX_DEPTH__
$AppName = '__APP_NAME__'

function Export-Element {
    param($elem, $depth = 0)
    $r = $elem.Current
    $obj = @{
        role   = $r.ControlType.ProgrammaticName -replace '^ControlType\.',''
        name   = $r.Name
        value  = if ($r.Value -is [string]) { $r.Value } else { $null }
        enabled = $r.IsEnabled
        x      = [int]$r.BoundingRectangle.X
        y      = [int]$r.BoundingRectangle.Y
        width  = [int]$r.BoundingRectangle.Width
        height = [int]$r.BoundingRectangle.Height
        identifier = $r.AutomationId
        focused = $r.HasKeyboardFocus
        actions = @($elem.GetSupportedPatterns() | ForEach-Object { $_.ProgrammaticName -replace '^Pattern\.','' })
        children = @()
        children_count = 0
        truncated = $false
    }
    $children = $elem.FindAll([System.Windows.Automation.TreeScope]::Children,
                              [System.Windows.Automation.Condition]::TrueCondition)
    $obj.children_count = $children.Count
    if ($depth -lt $MaxDepth) {
        for ($i = 0; $i -lt $children.Count; $i++) {
            $obj.children += (Export-Element $children[$i] ($depth + 1))
        }
        if (@($obj.children | Where-Object { $_.truncated }).Count -gt 0) {
            $obj.truncated = $true
        }
    } elseif ($children.Count -gt 0) {
        # Depth limit reached with children unread: the count above is the
        # evidence, and this flag must survive to the parser.
        $obj.truncated = $true
    }
    return $obj
}

$root = [System.Windows.Automation.AutomationElement]::RootElement
# Find the named window when the caller named one; otherwise take the first
# window that owns a native handle (the old behaviour).
$cond = [System.Windows.Automation.ControlTypeCondition]::Window
$allWindows = $root.FindAll([System.Windows.Automation.TreeScope]::Children, $cond)
$target = $null
if ($AppName -ne '') {
    for ($i = 0; $i -lt $allWindows.Count; $i++) {
        if ($allWindows[$i].Current.Name -like ('*' + $AppName + '*')) {
            $target = $allWindows[$i]
            break
        }
    }
}
if (-not $target) {
    for ($i = 0; $i -lt $allWindows.Count; $i++) {
        if ($allWindows[$i].Current.NativeWindowHandle -ne 0) {
            $target = $allWindows[$i]
            break
        }
    }
}
if (-not $target -and $allWindows.Count -gt 0) {
    $target = $allWindows[0]
}

if ($target) {
    $tree = Export-Element $target
    $tree | ConvertTo-Json -Depth 10 -Compress
} else {
    '{"role":"desktop","name":"","children":[]}'
}
"#
        .replace("__MAX_DEPTH__", &max_depth.to_string())
        .replace("__APP_NAME__", &app)
    }

    /// Parse the JSON returned by PowerShell into a tree of elements.
    ///
    /// The PowerShell output is already hierarchical (`children` arrays), so
    /// we preserve the nesting instead of flattening it.
    fn parse_json_tree(value: &Value) -> Vec<UiElement> {
        Self::parse_element(value).into_iter().collect()
    }

    fn parse_element(value: &Value) -> Option<UiElement> {
        let obj = value.as_object()?;
        let children = obj
            .get("children")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(Self::parse_element).collect())
            .unwrap_or_default();

        Some(UiElement {
            role: obj
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
            name: obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            value: obj.get("value").and_then(|v| v.as_str()).map(String::from),
            enabled: obj.get("enabled").and_then(|v| v.as_bool()),
            x: obj.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            y: obj.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            width: obj.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            height: obj.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
            identifier: obj
                .get("identifier")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from),
            actions: obj.get("actions").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            }),
            focused: obj.get("focused").and_then(|v| v.as_bool()),
            children_count: obj
                .get("children_count")
                .and_then(|v| v.as_u64())
                .map(|v| v.min(u32::MAX as u64) as u32),
            truncated: obj
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            children,
        })
    }

    /// Build a PowerShell script that performs a native UIA action on the
    /// element at `path` (a child-index path from the target window).
    fn build_action_script(
        action: &str,
        app: Option<&str>,
        path: &[usize],
        value: Option<&str>,
    ) -> String {
        let path_list = path
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        // Single quotes inside a PowerShell single-quoted string are doubled.
        let app_pattern = app.unwrap_or("").replace('\'', "''");
        let value_literal = value.unwrap_or("").replace('\'', "''");

        let action_body = match action {
            "press" => r#"
try { $p = $elem.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern); $p.Invoke(); '{"ok":true,"result":"invoked"}' }
catch {
    try { $p = $elem.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern); $p.Select(); '{"ok":true,"result":"selected"}' }
    catch {
        try { $p = $elem.GetCurrentPattern([System.Windows.Automation.LegacyIAccessiblePattern]::Pattern); $p.DoDefaultAction(); '{"ok":true,"result":"default_action"}' }
        catch { '{"ok":false,"error":"element exposes no invoke pattern"}' }
    }
}"#
                .to_string(),
            "focus" => r#"
try { $elem.SetFocus(); '{"ok":true,"result":"focused"}' }
catch { '{"ok":false,"error":"element cannot take focus"}' }"#
                .to_string(),
            "set_value" => format!(
                r#"
try {{ $p = $elem.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern); $p.SetValue('{value_literal}'); '{{"ok":true,"result":"value_set"}}' }}
catch {{ '{{"ok":false,"error":"element has no settable value"}}' }}"#
            ),
            _ => String::new(),
        };

        format!(
            r#"
Add-Type -AssemblyName UIAutomationClient -ErrorAction Stop

$path = @({path_list})
$root = [System.Windows.Automation.AutomationElement]::RootElement
$cond = [System.Windows.Automation.ControlTypeCondition]::Window
$windows = $root.FindAll([System.Windows.Automation.TreeScope]::Children, $cond)

$target = $null
if ('{app_pattern}' -ne '') {{
    for ($i = 0; $i -lt $windows.Count; $i++) {{
        if ($windows[$i].Current.Name -like '*{app_pattern}*') {{ $target = $windows[$i]; break }}
    }}
}}
if (-not $target) {{
    for ($i = 0; $i -lt $windows.Count; $i++) {{
        if ($windows[$i].Current.NativeWindowHandle -ne 0) {{ $target = $windows[$i]; break }}
    }}
}}
if (-not $target -and $windows.Count -gt 0) {{ $target = $windows[0] }}
if (-not $target) {{ '{{"ok":false,"error":"no window"}}'; exit }}

$elem = $target
foreach ($i in $path) {{
    $kids = $elem.FindAll([System.Windows.Automation.TreeScope]::Children,
                          [System.Windows.Automation.Condition]::TrueCondition)
    if ($i -ge $kids.Count) {{ '{{"ok":false,"error":"path out of range"}}'; exit }}
    $elem = $kids[$i]
}}
{action_body}
"#
        )
    }

    /// Run a native UIA action against an element path.
    async fn run_action(action: &str, args: &Value) -> crate::Result<ToolExecutionResult> {
        let Some(path) = args["path"].as_array().and_then(|values| {
            values
                .iter()
                .map(|v| v.as_u64().map(|n| n as usize))
                .collect::<Option<Vec<_>>>()
        }) else {
            return Ok(ToolExecutionResult::error(
                "an accessibility action needs a child-index `path`",
            ));
        };

        let script =
            Self::build_action_script(action, args["app"].as_str(), &path, args["value"].as_str());
        if script.is_empty() {
            return Ok(ToolExecutionResult::error(format!(
                "unsupported accessibility action '{action}'"
            )));
        }

        let (success, stdout, stderr) = Self::run_ps(&script).await?;
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|_| {
            serde_json::json!({ "ok": false, "error": if stderr.is_empty() { stdout.clone() } else { stderr.clone() } })
        });
        let ok = parsed.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);

        if success && ok {
            Ok(ToolExecutionResult::success("ok").with_data(serde_json::json!({
                "success": true,
                "action": action,
                "path": path,
                "result": parsed.get("result").cloned().unwrap_or_default(),
            })))
        } else {
            let error = parsed
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("accessibility action failed")
                .to_string();
            Ok(ToolExecutionResult::error(error.clone()).with_data(serde_json::json!({
                "success": false,
                "action": action,
                "path": path,
                "error": error,
            })))
        }
    }

    async fn run_ps(script: &str) -> crate::Result<(bool, String, String)> {
        let output = timeout(
            Duration::from_secs(15),
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    script,
                ])
                .output(),
        )
        .await;
        match output {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Ok((out.status.success(), stdout, stderr))
            }
            Ok(Err(e)) => Ok((false, String::new(), format!("PowerShell spawn error: {}", e))),
            Err(_) => Ok((false, String::new(), "PowerShell timed out".to_string())),
        }
    }
}

#[async_trait]
impl Tool for WindowsAccessibilityTool {
    fn name(&self) -> &str {
        "windows_accessibility"
    }

    fn description(&self) -> &str {
        "Query the Windows accessibility/UIAutomation tree for the active window. Returns a \
         structured list of buttons, text fields, menus, and other UI elements. Uses the native \
         UIA engine by default; the legacy PowerShell + .NET UIAutomationClient path is available \
         with SYSCITY_WINDOWS_NATIVE_UIA=0."
    }

    fn capabilities(&self) -> crate::platform_tools::ToolCapabilities {
        crate::platform_tools::capabilities::observe(&["computer", "windows", "accessibility"])
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Query UI tree via UIAutomation",
            serde_json::json!({
                "app": {
                    "type": "string",
                    "description": "Window title pattern to inspect (partial match). If omitted, inspects the foreground window."
                },
                "action": {
                    "type": "string",
                    "enum": ["tree", "press", "focus", "set_value"],
                    "description": "tree (default) reads the element tree; the others act on the element at `path`."
                },
                "path": {
                    "type": "array",
                    "items": { "type": "integer" },
                    "description": "Child-index path to the element: [window, child, grandchild, ...], 0-based."
                },
                "value": {
                    "type": "string",
                    "description": "Value to set, for action=set_value."
                },
                "max_depth": {
                    "type": "integer",
                    "description": "How deep to walk the tree (1–16, default 3)."
                }
            }),
            Vec::<String>::new(),
        )
    }

    async fn execute(
        &self,
        args: Value,
        _context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        if let Some(action) = args["action"].as_str().filter(|a| *a != "tree") {
            #[cfg(target_os = "windows")]
            if let Some(result) = self.try_native_action(action, &args).await {
                return result;
            }
            return Self::run_action(action, &args).await;
        }

        #[cfg(target_os = "windows")]
        if let Some(result) = self.try_native_tree(&args).await {
            return result;
        }
        info!("Querying Windows accessibility tree");

        let max_depth = args["max_depth"]
            .as_u64()
            .map(|d| d.clamp(1, 16) as u32)
            .unwrap_or(3);
        let script = Self::build_ui_tree_script(args["app"].as_str(), max_depth);
        let (success, stdout, stderr) = Self::run_ps(&script).await?;

        let mut result = AccessibilityResult {
            success,
            app: None,
            elements: Vec::new(),
            raw_output: Some(stdout.clone()),
            error: if success { None } else { Some(stderr.clone()) },
        };

        if success {
            match serde_json::from_str::<Value>(&stdout) {
                Ok(json) => {
                    result.app = json.get("name").and_then(|v| v.as_str()).map(String::from);
                    result.elements = Self::parse_json_tree(&json);
                }
                Err(e) => {
                    warn!("Failed to parse UIAutomation JSON output: {}", e);
                    result.success = false;
                    result.error = Some(format!("JSON parse error: {}", e));
                }
            }
        } else {
            warn!("UIAutomation query failed: {}", stderr);
        }

        let json = serde_json::to_string_pretty(&result).map_err(crate::ComputerError::from)?;
        let mut data = serde_json::to_value(&result)?;
        Self::attach_local_ui_diagnostics(&mut data, "powershell", &result.elements);

        if result.success {
            Ok(ToolExecutionResult::success(json).with_data(data))
        } else {
            Ok(
                ToolExecutionResult::error(result.error.clone().unwrap_or_default())
                    .with_data(data),
            )
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        cfg!(target_os = "windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_accessibility_tool_creation() {
        let tool = WindowsAccessibilityTool::new();
        assert_eq!(tool.name(), "windows_accessibility");
        assert!(tool.description().contains("UIAutomation"));
    }

    /// The depth the caller asked for reaches the walker; it used to be
    /// frozen at 3, so a deep tree came back shallow and looked empty.
    #[test]
    fn the_tree_script_honours_the_requested_depth() {
        let shallow = WindowsAccessibilityTool::build_ui_tree_script(None, 2);
        assert!(shallow.contains("$MaxDepth = 2"), "{shallow}");
        assert!(shallow.contains("if ($depth -lt $MaxDepth)"));
        let deep = WindowsAccessibilityTool::build_ui_tree_script(None, 12);
        assert!(deep.contains("$MaxDepth = 12"));
    }

    /// Focus decides where a bare `type` / `key_press` lands, so the tree
    /// reports it; it used to be the one fact the script never read.
    #[test]
    fn the_tree_script_reports_keyboard_focus() {
        let script = WindowsAccessibilityTool::build_ui_tree_script(None, 3);
        assert!(script.contains("HasKeyboardFocus"), "{script}");
    }

    /// The app argument used to be accepted by the schema and then ignored by
    /// the tree branch.
    #[test]
    fn the_tree_script_targets_the_named_window() {
        let script = WindowsAccessibilityTool::build_ui_tree_script(Some("Calculator"), 3);
        assert!(script.contains("$AppName = 'Calculator'"), "{script}");
        // An apostrophe in a window title must not end the PowerShell string.
        let quoted = WindowsAccessibilityTool::build_ui_tree_script(Some("Bob's App"), 3);
        assert!(quoted.contains("$AppName = 'Bob''s App'"), "{quoted}");
        let foreground = WindowsAccessibilityTool::build_ui_tree_script(None, 3);
        assert!(foreground.contains("$AppName = ''"));
    }

    #[test]
    fn the_tree_script_reports_truncation_evidence() {
        let script = WindowsAccessibilityTool::build_ui_tree_script(None, 2);
        assert!(script.contains("children_count"), "{script}");
        assert!(script.contains("truncated"), "{script}");
        assert!(
            script.contains("$obj.truncated = $true"),
            "depth-limit nodes must be marked truncated: {script}"
        );
        // Partial window titles match as the schema promises.
        assert!(script.contains("-like ('*' + $AppName + '*')"), "{script}");
    }

    #[test]
    fn parsed_children_count_and_truncated_survive() {
        let json = serde_json::json!({
            "role": "Window",
            "name": "W",
            "children": [],
            "children_count": 4,
            "truncated": true
        });
        let elements = WindowsAccessibilityTool::parse_json_tree(&json);
        assert_eq!(elements[0].children_count, Some(4));
        assert!(elements[0].truncated);
    }

    #[test]
    fn test_parse_json_tree() {
        let json = serde_json::json!({
            "role": "Window",
            "name": "Calculator",
            "enabled": true,
            "x": 0, "y": 0, "width": 400, "height": 600,
            "children": [
                {
                    "role": "Button",
                    "name": "7",
                    "enabled": true,
                    "x": 10, "y": 100, "width": 50, "height": 50,
                    "children": []
                },
                {
                    "role": "Edit",
                    "name": "Display",
                    "value": "0",
                    "enabled": true,
                    "x": 10, "y": 10, "width": 380, "height": 40,
                    "children": []
                }
            ]
        });

        let elements = WindowsAccessibilityTool::parse_json_tree(&json);
        assert_eq!(elements.len(), 1, "should have 1 top-level window");
        assert_eq!(elements[0].role, "Window");
        assert_eq!(elements[0].children.len(), 2);
        assert_eq!(elements[0].children[0].role, "Button");
        assert_eq!(elements[0].children[1].role, "Edit");
        assert_eq!(elements[0].children[1].value.as_deref(), Some("0"));
    }

    #[cfg(any(target_os = "windows", test))]
    fn native_element(
        id: &str,
        role: &str,
        label: Option<&str>,
        children: Vec<NativeUiElement>,
    ) -> NativeUiElement {
        NativeUiElement {
            id: id.to_string(),
            role: role.to_string(),
            label: label.map(String::from),
            value: None,
            bounds: Some(crate::Rect::new(10, 20, 100, 40)),
            enabled: crate::Tri::Known(true),
            focused: crate::Tri::Known(false),
            actions: Some(vec!["Invoke".to_string()]),
            children,
            children_count: Some(0),
            truncated: false,
        }
    }

    #[test]
    fn native_element_conversion_preserves_output_fields() {
        let child = native_element("uat_child", "Edit", Some("Name"), Vec::new());
        let mut root = native_element("uat_root", "Window", Some("Notepad"), vec![child]);
        root.value = Some("hello".to_string());
        root.focused = crate::Tri::Known(true);
        root.children_count = Some(1);
        root.truncated = true;

        let local = WindowsAccessibilityTool::local_element_from_native(&root);
        assert_eq!(local.role, "Window");
        assert_eq!(local.name, "Notepad");
        assert_eq!(local.value.as_deref(), Some("hello"));
        assert_eq!(local.enabled, Some(true));
        assert_eq!(local.focused, Some(true));
        assert_eq!((local.x, local.y, local.width, local.height), (10, 20, 100, 40));
        assert_eq!(local.children_count, Some(1));
        assert!(local.truncated);
        assert_eq!(local.children.len(), 1);
        assert_eq!(local.children[0].role, "Edit");
        assert_eq!(local.children[0].name, "Name");
        assert_eq!(local.children[0].identifier, None);
    }

    #[tokio::test]
    async fn native_action_path_resolves_native_token_from_latest_snapshot() {
        use crate::element_index::SnapshotCache;
        let cache = SnapshotCache::new(4);
        let tree = vec![native_element(
            "uat_root",
            "Window",
            Some("Notepad"),
            vec![native_element(
                "uat_button",
                "Button",
                Some("Save"),
                Vec::new(),
            )],
        )];
        let snapshot = cache.store(tree, Some("Notepad".to_string())).await;

        let target = WindowsAccessibilityTool::resolve_native_action_target(
            &snapshot,
            &[0, 0],
            Some("Notepad"),
            Some(Some("Notepad")),
        )
        .expect("resolve native token");
        let element = target.element.expect("element");
        assert_eq!(element.id, "uat_button");
        assert_eq!(element.role, "Button");
        assert_eq!(element.label.as_deref(), Some("Save"));
        assert_eq!(target.snapshot, Some(snapshot.id));
    }

    #[tokio::test]
    async fn native_action_path_refuses_stale_or_mismatched_snapshots() {
        use crate::element_index::SnapshotCache;
        let cache = SnapshotCache::new(4);
        let snapshot = cache
            .store(
                vec![native_element(
                    "uat_root",
                    "Window",
                    Some("Notepad"),
                    Vec::new(),
                )],
                Some("Notepad".to_string()),
            )
            .await;

        let mismatch = WindowsAccessibilityTool::resolve_native_action_target(
            &snapshot,
            &[0],
            Some("Calculator"),
            Some(Some("Notepad")),
        )
        .expect_err("app mismatch must refuse");
        assert!(mismatch.contains("does not match app"), "{mismatch}");

        let missing = WindowsAccessibilityTool::resolve_native_action_target(
            &snapshot,
            &[0, 7],
            Some("Notepad"),
            Some(Some("Notepad")),
        )
        .expect_err("missing path must refuse");
        assert!(missing.contains("not in the current native UI snapshot"), "{missing}");

        let no_query = WindowsAccessibilityTool::resolve_native_action_target(
            &snapshot,
            &[0],
            Some("Calculator"),
            None,
        )
        .expect_err("unverified app query must refuse");
        assert!(no_query.contains("does not match app"), "{no_query}");
    }

    #[tokio::test]
    async fn native_action_path_without_native_token_is_stale() {
        use crate::element_index::SnapshotCache;
        let cache = SnapshotCache::new(4);
        // An element whose id was assigned from the snapshot path rather than
        // a native UIA look token cannot be acted on by index guesswork.
        let mut root = native_element("", "Window", Some("Notepad"), Vec::new());
        root.id.clear();
        let snapshot = cache.store(vec![root], Some("Notepad".to_string())).await;
        assert!(!snapshot.roots[0].id.starts_with("uat_"));
        let error = WindowsAccessibilityTool::resolve_native_action_target(
            &snapshot,
            &[0],
            Some("Notepad"),
            Some(Some("Notepad")),
        )
        .expect_err("path-only id must be refused");
        assert!(error.contains("no native UIA token"), "{error}");
    }

    #[test]
    fn native_result_labels_distinguish_toggle_select_and_expand() {
        use serde_json::json;
        assert_eq!(
            WindowsAccessibilityTool::native_result_label(
                "press",
                Some(&json!({"pattern": "toggle"}))
            ),
            "toggled"
        );
        assert_eq!(
            WindowsAccessibilityTool::native_result_label(
                "press",
                Some(&json!({"pattern": "selection_item"}))
            ),
            "selected"
        );
        assert_eq!(
            WindowsAccessibilityTool::native_result_label(
                "press",
                Some(&json!({"pattern": "expand_collapse"}))
            ),
            "expanded"
        );
        assert_eq!(WindowsAccessibilityTool::native_result_label("press", None), "invoked");
        assert_eq!(WindowsAccessibilityTool::native_result_label("focus", None), "focused");
        assert_eq!(WindowsAccessibilityTool::native_result_label("set_value", None), "value_set");
    }

    #[test]
    fn native_action_success_result_preserves_evidence_and_error_paths() {
        let evidence =
            crate::ActionEvidence::new(crate::Rung::AxAction, crate::ActionEffect::Confirmed)
                .with_delivery(crate::DeliveryDisposition::DeliveredVerified)
                .with_native_backend("uia:com")
                .with_dispatched(true);
        let success = crate::ActionResult::success("ok")
            .with_data(serde_json::json!({ "pattern": "toggle", "action": "press" }))
            .with_evidence(evidence);
        let result = WindowsAccessibilityTool::native_action_success_result(
            "press",
            &[0, 0],
            success,
            "uia:com",
            7,
        );
        assert!(result.success);
        assert_eq!(result.output, "ok");
        let data = result.data.expect("data");
        assert_eq!(data["success"], true);
        assert_eq!(data["action"], "press");
        assert_eq!(data["path"], serde_json::json!([0, 0]));
        assert_eq!(data["backend"], "uia:com");
        assert_eq!(data["generation"], 7);
        assert_eq!(data["result"], "toggled");
        assert_eq!(data["pattern"], "toggle");
        assert_eq!(data["evidence"]["native_backend"], "uia:com");

        let failure = crate::ActionResult::error("refused: stale element");
        let result = WindowsAccessibilityTool::native_action_success_result(
            "press",
            &[0],
            failure,
            "uia:com",
            8,
        );
        assert!(!result.success);
        let error = result.error.expect("error");
        assert!(error.contains("refused: stale element"), "{error}");
        let data = result.data.expect("data");
        assert_eq!(data["success"], false);
        assert_eq!(data["error"], "refused: stale element");
    }

    #[test]
    fn native_action_error_result_carries_refusal_code_and_recovery() {
        let refusal = crate::PreflightRefusal::new(
            crate::PreflightRefusalCode::StaleObservation,
            "the tree changed after the snapshot",
        );
        let result = WindowsAccessibilityTool::native_action_error_result(
            "press",
            &[0, 1],
            "re-read the tree",
            "uia:com",
            4,
            Some(&refusal),
        );
        assert!(!result.success);
        assert_eq!(result.error.as_deref(), Some("re-read the tree"));
        let data = result.data.expect("data");
        assert_eq!(data["success"], false);
        assert_eq!(data["error"], "re-read the tree");
        assert_eq!(data["path"], serde_json::json!([0, 1]));
        assert_eq!(data["backend"], "uia:com");
        assert_eq!(data["generation"], 4);
        assert_eq!(data["refusal"]["code"], "stale_observation");
        assert_eq!(data["evidence"]["effect"], "refused");
        assert_eq!(data["evidence"]["delivery"], "not_delivered");
        assert_eq!(data["evidence"]["native_backend"], "uia:com");
        assert_eq!(data["evidence"]["preflight_refusal"]["code"], "stale_observation");
        assert_eq!(data["evidence"]["recovery"], refusal.recovery);
    }

    #[test]
    fn native_snapshot_refusal_requires_reobserving() {
        let refusal =
            WindowsAccessibilityTool::native_snapshot_refusal("element has no native UIA token");
        assert_eq!(refusal.code, crate::PreflightRefusalCode::StaleObservation);
        assert!(refusal.recovery.contains("re-read"));
    }
}
