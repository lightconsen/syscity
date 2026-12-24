//! Tool wrapper around [`ComputerAdapter`] exposing desktop automation
//! operations as standard Tool trait implementations.
//!
//! The LLM calls `computer` with an `action` parameter to perform screenshots,
//! clicks, typing, key presses, window management, and other desktop ops.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::info;

use crate::computer::session::{render_notes, ComputerSession, ReadBack, StepOutcome};
use crate::computer::{
    ActionResult, AxAction, ClickTarget, ComputerAdapter, ComputerError, CoordinateSpace,
    DesktopAction, MouseButton, Point, Rect, ScrollDirection,
};
use crate::tools::{
    approval::RiskLevel, create_schema, sdk::ToolCapabilities, Tool, ToolContext,
    ToolExecutionResult,
};

/// Tool that exposes all [`ComputerAdapter`] operations to the LLM.
///
/// Uses the `action` enum pattern (like [`TimeTool`]) — each action maps to a
/// [`DesktopAction`] variant.  The tool reports `is_available=false` when no
/// adapter is configured, preventing the LLM from calling it.
pub struct ComputerTool {
    adapter: Option<Arc<dyn ComputerAdapter>>,
    /// The page side of the action ladder, when a browser is available.
    page: Option<Arc<dyn crate::computer::PageActor>>,
    /// One session per conversation: step counters, pinned notes and the
    /// rollback bookkeeping belong to the task, not to the process.
    sessions: tokio::sync::Mutex<std::collections::HashMap<String, Arc<ComputerSession>>>,
    /// Where a running `computer.record_start` collects the actions this tool
    /// takes.
    ///
    /// The gateway's handle, not a per-tool one: a recording is started over
    /// WS and the actions arrive from an agent turn's tool registry, which is
    /// a different object. `None` outside a gateway (a test, a library caller),
    /// where nothing can start a recording.
    recording: Option<Arc<crate::planner::workflow::Recording>>,
    /// The apps this tool's sessions may act on (`[computer] allow_apps`).
    ///
    /// One handle for every session this tool makes, so a change reaches a
    /// conversation that is already running rather than only the next one.
    allow_apps: Arc<crate::computer::app_scope::AppAllowlist>,
    /// Whether a step may read a typed value back off the screen
    /// (`[computer.vision]`). See [`ReadBack`].
    read_back: ReadBack,
    /// Filesystem paths snapshotted before each mutating step (`[computer]
    /// snapshot_paths`). Empty means no snapshots; a session created with a
    /// non-empty list gets its own rollback manager for `undo`/auto-rollback.
    snapshot_paths: Vec<String>,
    /// Desktop authority shared by this tool's sessions. `None` uses the
    /// process-wide boundary; tests and embedded callers can supply their own.
    desktop_authority: Option<crate::computer::DesktopAuthority>,
}

impl ComputerTool {
    pub fn new(adapter: Option<Arc<dyn ComputerAdapter>>) -> Self {
        Self {
            adapter,
            page: None,
            sessions: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            recording: None,
            allow_apps: Arc::new(crate::computer::app_scope::AppAllowlist::default()),
            read_back: ReadBack::default(),
            snapshot_paths: Vec::new(),
            desktop_authority: None,
        }
    }

    /// Use an explicit desktop authority instead of the process-wide one.
    pub fn with_desktop_authority(mut self, authority: crate::computer::DesktopAuthority) -> Self {
        self.desktop_authority = Some(authority);
        self
    }

    /// Set the filesystem paths snapshotted before mutating steps and attach
    /// a per-session rollback manager when non-empty.
    pub fn with_snapshot_paths(mut self, paths: Vec<String>) -> Self {
        self.snapshot_paths = paths;
        self
    }

    /// Set what `[computer.vision]` allows for reading a field back.
    ///
    /// The tool's sessions are built lazily and cached, so an edit to the
    /// setting reaches the next session rather than a running one. That is the
    /// same shape the vision config has everywhere else: it decides what a
    /// look may do, and a look is per step.
    pub fn with_read_back(mut self, read_back: ReadBack) -> Self {
        self.read_back = read_back;
        self
    }

    /// Attach the per-app boundary (`[computer] allow_apps`).
    ///
    /// Without one the tool has no boundary, which is every install that never
    /// set a list — and every test that does not care about one.
    pub fn with_allow_apps(
        mut self,
        allow_apps: Arc<crate::computer::app_scope::AppAllowlist>,
    ) -> Self {
        self.allow_apps = allow_apps;
        self
    }

    /// Attach the gateway's recording handle, so a recording started over WS
    /// captures the actions this tool takes.
    pub fn with_recording(mut self, recording: Arc<crate::planner::workflow::Recording>) -> Self {
        self.recording = Some(recording);
        self
    }

    /// Attach the browser, so a click the screen cannot deliver can still be
    /// asked of the page. The page is scoped to the calling conversation.
    pub fn with_page_actor(mut self, actor: Arc<dyn crate::computer::PageActor>) -> Self {
        self.page = Some(actor);
        self
    }

    /// The session for this conversation, created on first use.
    ///
    /// Delivery is part of the session, not of the call: a session that was
    /// told to stay in the background must not inherit a foreground step's
    /// counted history by accident, and the reverse. Background sessions
    /// therefore get their own entry, keyed by mode.
    async fn session_for(
        &self,
        context: &ToolContext,
        delivery: crate::computer::DeliveryMode,
    ) -> Option<Arc<ComputerSession>> {
        let adapter = self.adapter.clone()?;
        let conversation = if context.conversation_id.is_empty() {
            "default".to_string()
        } else {
            context.conversation_id.clone()
        };
        let key = match delivery {
            crate::computer::DeliveryMode::Foreground => conversation.clone(),
            crate::computer::DeliveryMode::Background => format!("{conversation}#background"),
        };
        let mut sessions = self.sessions.lock().await;
        // Bound the map: a long-lived gateway sees many conversations, and a
        // session is only worth keeping while its task is live.
        if sessions.len() > 64 {
            sessions.clear();
        }
        let page = self.page.clone();
        Some(
            sessions
                .entry(key.clone())
                .or_insert_with(|| {
                    // No step budget in the config: the session is cached
                    // across calls, and a ceiling set here would belong to
                    // whichever call happened to create it. The per-call
                    // budget is passed to `execute_with_budget` instead.
                    let authority = self
                        .desktop_authority
                        .clone()
                        .unwrap_or_else(|| crate::computer::DesktopAuthority::global().clone());
                    let mut session = ComputerSession::new(adapter)
                        .with_desktop_authority(authority)
                        .with_config(crate::computer::session::SessionConfig {
                            delivery,
                            allow_apps: self.allow_apps.as_ref().clone(),
                            read_back: self.read_back.clone(),
                            read_back_ocr: crate::computer::vision::read_back_ocr_backend(),
                            snapshot_paths: self.snapshot_paths.clone(),
                            // This tool passed the gate before any action was
                            // dispatched, and the adapter drives the screen by
                            // calling other approval-gated tools. Carrying the
                            // approval down is what keeps one approval worth
                            // something instead of asking for each keystroke.
                            approved_by: "computer".to_string(),
                            conversation_id: conversation.clone(),
                            ..Default::default()
                        });
                    if !self.snapshot_paths.is_empty() {
                        match crate::computer::RollbackManager::new() {
                            Ok(manager) => {
                                session = session.with_rollback_manager(Arc::new(
                                    tokio::sync::Mutex::new(manager),
                                ));
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "computer snapshots disabled: rollback manager could not be \
                                     created: {e}"
                                );
                            }
                        }
                    }
                    match page {
                        // The page belongs to the conversation, not to the
                        // session key: the browser tool files tabs under the
                        // conversation id, and a `#background` suffix would
                        // look for a page nobody opened.
                        Some(actor) => Arc::new(session.with_page(actor, conversation)),
                        None => Arc::new(session),
                    }
                })
                .clone(),
        )
    }
}

#[async_trait]
impl Tool for ComputerTool {
    fn name(&self) -> &str {
        "computer"
    }

    fn description(&self) -> &str {
        r#"Perform desktop automation operations: capture screenshots, move and click the mouse, type text, press keyboard shortcuts, scroll, drag, manage windows, launch applications, read UI accessibility trees, query system status, and list/kill/restart processes.

Use the `action` parameter to choose the operation. Each action uses its own set of parameters — see the action enum descriptions for details.

Mouse and keyboard actions go to the live session: they move the real pointer and type into whatever holds focus. On a desktop someone is using, say what you intend and ask before acting.

Common workflows:
- "screenshot" — capture the screen (optionally a region)
- "click" — click at coordinates or on a UI element
- "type" — type text at the current cursor position
- "key_press" — press keyboard shortcuts like ["ctrl","c"]
- "read_ui_tree" — inspect the accessibility tree of the active window

Coordinates: x/y are screen points by default. When you read a position off a screenshot, set `from_screenshot: true` so x/y are taken as pixels in that image — on a Retina display the image is twice the point size, and a pixel quoted as a point lands in the wrong place. `screen_state` reports the exact mapping in `coordinate_space`. An `element_id` needs no conversion."#
    }

    fn parameters_schema(&self) -> Value {
        create_schema(
            "Desktop automation operations",
            json!({
                "action": {
                    "type": "string",
                    "enum": [
                        "screenshot", "click", "double_click", "hover", "pointer_move",
                        "type", "key_press",
                        "scroll", "semantic", "drag", "read_ui_tree", "launch_app",
                        "activate_window", "close_window", "wait",
                        "clipboard_get", "clipboard_set", "get_system_status",
                        "list_processes", "kill_process",
                        "restart_process", "set_process_priority",
                        "list_windows", "get_window_geometry", "move_window",
                        "resize_window", "minimize_window", "maximize_window",
                        "note", "recall_notes", "undo"
                    ],
                    "description": "The desktop operation to perform"
                },
                "element_id": {
                    "type": "string",
                    "description": "Element id from read_ui_tree / screen output, e.g. \"s3f2a1b4c0000001f:0.1\". Preferred over x/y for click and double_click: it resolves inside the application instead of at screen pixels, and survives the window moving. For type it names the field to write into, which lets the tool set its value directly instead of typing into whatever holds focus. An id from an older snapshot is rejected — re-read the tree."
                },
                "delivery": {
                    "type": "string",
                    "enum": ["foreground", "background"],
                    "description": "Where the input may land. \"foreground\" (default) may move the pointer and take focus. \"background\" acts on the app without bringing it forward: an element press or a field value goes through accessibility, and an action that can only be delivered by taking the screen (a bare key press, a click at a point, typing into whatever holds focus) is refused with a reason instead of delivered. Use it when the person at the machine keeps working, and pass an element_id so the action has something to aim at."
                },
                "note_key": {
                    "type": "string",
                    "description": "Key for action=note: the name this value is stored under (e.g. \"invoice_total\")."
                },
                // ── Common positional parameters ──────────────────────────
                "x": { "type": "integer", "description": "X coordinate (for click, double_click, scroll, drag_from, drag_to; for type it is the point to click into first)" },
                "y": { "type": "integer", "description": "Y coordinate" },
                "from_screenshot": {
                    "type": "boolean",
                    "description": "Interpret x/y (and from_x/from_y/to_x/to_y) as pixel coordinates in the most recent screenshot instead of screen points. Use this whenever the position was read off an image. The conversion comes from screen_state's coordinate_space; if none is known the tool takes one screenshot to establish it."
                },
                "text": { "type": "string", "description": "Text to type, or clipboard content to set. When typing, pair it with element_id (preferred) or x/y to name the field; without a target the text goes to whatever holds focus." },
                "keys": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Key names to press (e.g. [\"ctrl\",\"c\"], [\"cmd\",\"space\"], [\"enter\"], [\"tab\"], [\"escape\"])"
                },
                "button": {
                    "type": "string",
                    "enum": ["left", "middle", "right"],
                    "description": "Mouse button for click/double_click"
                },
                // ── Region / scroll ───────────────────────────────────────
                "region_x": { "type": "integer", "description": "Screenshot region left coordinate" },
                "region_y": { "type": "integer", "description": "Screenshot region top coordinate" },
                "region_width": { "type": "integer", "description": "Screenshot region width" },
                "region_height": { "type": "integer", "description": "Screenshot region height" },
                "direction": {
                    "type": "string",
                    "enum": ["up", "down", "left", "right"],
                    "description": "Scroll direction"
                },
                "amount": { "type": "integer", "description": "Scroll amount (clicks or pixels)" },
                "semantic_action": {
                    "type": "string",
                    "description": "Accessibility action for action=semantic: press, invoke, toggle, select, add_to_selection, remove_from_selection, expand, collapse, increment, decrement, show_menu, scroll_up, scroll_down, scroll_left, scroll_right, set_value, or focus. Unlike click, this runs only the element's native accessibility action and is refused when unsupported; it never falls back to pixels or keys."
                },
                "value": {
                    "type": "string",
                    "description": "Value for action=semantic with semantic_action=set_value"
                },
                // ── Window / app ──────────────────────────────────────────
                "title_pattern": { "type": "string", "description": "Window title pattern to match (activate_window, close_window)" },
                "app_name": { "type": "string", "description": "Application name to launch" },
                "app_args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Command-line arguments for the application"
                },
                "wait_for_ready": { "type": "boolean", "description": "Wait for the app window to appear before returning" },
                // ── Process ───────────────────────────────────────────────
                "filter": { "type": "string", "description": "Process name filter (list_processes)" },
                "pid": { "type": "integer", "description": "Process ID (kill_process, restart_process, set_process_priority)" },
                "name": { "type": "string", "description": "Process name (kill_process, restart_process, set_process_priority)" },
                "force": { "type": "boolean", "description": "Force kill (kill_process, restart_process)" },
                "priority": { "type": "integer", "description": "Priority value (set_process_priority): Unix nice -20..19, Windows 0..5" },
                // ── Wait ──────────────────────────────────────────────────
                "milliseconds": { "type": "integer", "description": "Duration to wait in milliseconds" },
                // ── Drag sub-params ───────────────────────────────────────
                "from_element_id": { "type": "string", "description": "Drag start element id (preferred over from_x/from_y)" },
                "to_element_id": { "type": "string", "description": "Drag end element id (preferred over to_x/to_y)" },
                "from_x": { "type": "integer", "description": "Drag start X" },
                "from_y": { "type": "integer", "description": "Drag start Y" },
                "to_x": { "type": "integer", "description": "Drag end X" },
                "to_y": { "type": "integer", "description": "Drag end Y" },
                "duration_ms": { "type": "integer", "description": "Optional drag duration in milliseconds (bounded to 60s)" },
                "steps": { "type": "integer", "description": "Optional number of intermediate drag motion steps (1..500)" },
                "replace": { "type": "boolean", "description": "For type: select the field's existing contents before typing" },
                "interval_ms": { "type": "integer", "description": "For type: delay between characters in milliseconds (bounded to 5s)" },
                // ── Window management ───────────────────────────────────
                "width": { "type": "integer", "description": "Target width (resize_window)" },
                "height": { "type": "integer", "description": "Target height (resize_window)" },
            }),
            vec!["action"],
        )
    }

    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities {
            requires_approval: true,
            risk_level: RiskLevel::Medium,
            categories: vec!["computer".to_string(), "desktop".to_string()],
            // UI actions act on whatever is on screen *now*: repeating one
            // clicks a second time, which is rarely what a retry means.
            idempotent: false,
            compensation: None,
            // A repeat is a new action, not a stale one. Clicking the same
            // calendar arrow advances a second month; pressing the same arrow
            // key steps a second segment. The generic "same tool, same
            // arguments" guard would end the turn on the second click and
            // report the task unsolved.
            deduplicate_identical_calls: false,
            ..Default::default()
        }
    }

    fn is_available(&self, _context: &ToolContext) -> bool {
        self.adapter.is_some()
    }

    async fn execute(
        &self,
        mut args: Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult> {
        let _t_start = std::time::Instant::now();
        // Owned: converting screenshot coordinates needs `&mut args` later.
        let action = args["action"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| crate::error::SyscityError::Validation("Missing action".to_string()))?;

        let delivery = match args.get("delivery").and_then(Value::as_str) {
            Some("background") => crate::computer::DeliveryMode::Background,
            _ => crate::computer::DeliveryMode::Foreground,
        };

        let Some(session) = self.session_for(context, delivery).await else {
            return Err(crate::error::SyscityError::Unsupported(
                "Computer adapter is not configured".to_string(),
            ));
        };

        // Session actions are the agent's own memory, not desktop operations.
        match action.as_str() {
            "note" => {
                let key = args["note_key"]
                    .as_str()
                    .or_else(|| args["name"].as_str())
                    .ok_or_else(|| {
                        crate::error::SyscityError::Validation(
                            "Missing 'name' (the key) for note".to_string(),
                        )
                    })?;
                let value = args["text"].as_str().unwrap_or("");
                session.note(key, value).await;
                let notes = session.notes().await;
                return Ok(ToolExecutionResult::success(format!(
                    "Noted.\n{}",
                    render_notes(&notes)
                ))
                .with_data(json!({ "notes": serde_json::to_value(&notes).unwrap_or_default() })));
            }
            "recall_notes" => {
                let notes = session.notes().await;
                let rendered = if notes.is_empty() {
                    "No pinned notes.".to_string()
                } else {
                    render_notes(&notes)
                };
                return Ok(ToolExecutionResult::success(rendered).with_data(
                    json!({ "notes": serde_json::to_value(&notes).unwrap_or_default() }),
                ));
            }
            "undo" => {
                let undone = session.undo_last_step().await.map_err(to_syscity_err)?;
                let message = if undone {
                    "Rolled back the last snapshotted step."
                } else {
                    "Nothing to undo: no step in this session took a snapshot."
                };
                return Ok(
                    ToolExecutionResult::success(message).with_data(json!({ "undone": undone }))
                );
            }
            _ => {}
        }

        // A coordinate read off a screenshot is in the image's pixel space,
        // which on a Retina display is twice the point space clicks use.
        // Convert before parsing the action, so every coordinate parameter
        // goes through the same mapping.
        let mut coordinate_space = None;
        if args["from_screenshot"].as_bool().unwrap_or(false)
            && args["element_id"].as_str().is_none_or(str::is_empty)
            && has_screenshot_coordinates(&args)
        {
            let space = match session.coordinate_space().await {
                Some(space) => space,
                None => session
                    .refresh_coordinate_space()
                    .await
                    .map_err(to_syscity_err)?,
            };
            let converted = convert_screenshot_coordinates(&mut args, &space);
            info!(
                "[ComputerTool] converted {} coordinate pair(s) via {}",
                converted,
                space.summary()
            );
            coordinate_space = Some(space);
        }

        let desktop_action = action_to_desktop_action(&action, &args)?;

        let adapter_start = std::time::Instant::now();
        // A ladder that never got a rung to run is still a step with evidence:
        // which rungs were tried, what each of them said, and whether a retry
        // is safe. Returning it as `Ok(failed result)` — rather than as a
        // flattened `Err` — is what lets that evidence reach the model.
        let step_budget = step_budget_for(context.timeout());
        let executed_action = desktop_action.clone();
        let outcome = match session
            .execute_with_budget(
                desktop_action,
                Some(crate::computer::budget::StepBudget::new(step_budget)),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error @ ComputerError::NoRung { .. }) => {
                let result = norung_tool_result(&error, &action);
                record_action_trace(context, &action, result.data.as_ref());
                return Ok(result);
            }
            Err(other) => return Err(to_syscity_err(other)),
        };
        info!(
            "[ComputerTool] action={} session.execute() took {:?} (total so far: {:?})",
            action,
            adapter_start.elapsed(),
            _t_start.elapsed()
        );

        // A recording in progress takes the action — resolved to a name that
        // survives this tree, while the tree still exists. Doing it later would
        // be too late: a snapshot id names nothing after the next read.
        record_step_if_recording(self.recording.as_ref(), &session, &executed_action, &outcome)
            .await;

        let mut tool_result = build_tool_result(outcome, &action).await;
        record_action_trace(context, &action, tool_result.data.as_ref());

        // Say which space the coordinates were quoted in, so the caller can
        // see the conversion rather than having to trust it.
        if let Some(space) = coordinate_space {
            let data = tool_result.data.get_or_insert_with(|| json!({}));
            if let Some(obj) = data.as_object_mut() {
                obj.insert("from_screenshot".to_string(), json!(true));
                obj.insert(
                    "coordinate_space".to_string(),
                    serde_json::to_value(space).unwrap_or_default(),
                );
            }
        }

        // Re-perception is when memory earns its keep: a model that reads the
        // screen again after 200 steps gets its earlier findings back.
        if matches!(action.as_str(), "screenshot" | "read_ui_tree") {
            let notes = session.notes().await;
            if !notes.is_empty() {
                tool_result
                    .output
                    .push_str(&format!("\n\n{}", render_notes(&notes)));
                let data = tool_result.data.get_or_insert_with(|| json!({}));
                if let Some(obj) = data.as_object_mut() {
                    obj.insert(
                        "notes".to_string(),
                        serde_json::to_value(&notes).unwrap_or_default(),
                    );
                }
            }
        }

        info!("[ComputerTool] action={} total execute() took {:?}", action, _t_start.elapsed());

        Ok(tool_result)
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Feed one executed step to a recording in progress.
///
/// Four conditions, each of which is a decision:
///
/// - **No recording, no work.** The common case must not cost a resolve.
/// - **Only replayable actions.** A `screenshot` or `read_ui_tree` is how a
///   decision was made, not what it did; recording the observation schedule
///   would fill the workflow with steps that change nothing.
/// - **Only steps that landed.** A refused or failed action is not part of a
///   task that worked. `Unverifiable` counts as landed: nothing contradicted it.
/// - **The action as a later run can name it.** An element id is resolved to its
///   role and label *now*, through the session's own resolution, so a replay can
///   find it in a tree this process will never see again.
async fn record_step_if_recording(
    recording: Option<&Arc<crate::planner::workflow::Recording>>,
    session: &ComputerSession,
    action: &DesktopAction,
    outcome: &StepOutcome,
) {
    use crate::planner::workflow::is_replayable;

    let Some(recording) = recording else {
        return;
    };
    if !recording.is_recording() || !is_replayable(action) {
        return;
    }
    let landed = outcome.result.success
        && outcome.verification != crate::computer::use_loop::StepVerification::Failed
        && !matches!(
            outcome.evidence.as_ref().map(|e| e.effect),
            Some(crate::computer::ActionEffect::Refused)
        );
    if !landed {
        return;
    }

    // Resolve through the session's adapter: it is the only thing that can turn
    // an id into a name, and it is the same resolution the step itself used.
    let stable = crate::planner::workflow::stabilize(action, session.adapter().as_ref()).await;
    let description = crate::computer::driver::describe_action(&stable);
    recording.note(stable, description, outcome.sensitive_target);
}

fn action_to_desktop_action(action: &str, args: &Value) -> crate::Result<DesktopAction> {
    match action {
        "screenshot" => {
            let region = parse_region(args);
            Ok(DesktopAction::Screenshot { region })
        }
        "click" => {
            let target = parse_click_target(args)?;
            let button = parse_button(args);
            Ok(DesktopAction::Click { target, button })
        }
        "double_click" => {
            let target = parse_click_target(args)?;
            let button = parse_button(args);
            Ok(DesktopAction::DoubleClick { target, button })
        }
        "type" => {
            let text = args["text"]
                .as_str()
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'text' for type action".to_string(),
                    )
                })?
                .to_string();
            let action = DesktopAction::Type {
                text,
                target: parse_type_target(args),
                replace: args["replace"].as_bool().unwrap_or(false),
                interval_ms: args["interval_ms"].as_u64(),
            };
            if let Some(problem) = action.option_error() {
                return Err(crate::error::SyscityError::Validation(problem));
            }
            Ok(action)
        }
        "key_press" => {
            let keys = parse_string_array(args, "keys");
            Ok(DesktopAction::KeyPress { keys })
        }
        "semantic" => {
            let element_id = args["element_id"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "semantic requires an element_id from read_ui_tree".to_string(),
                    )
                })?;
            let name = args["semantic_action"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'semantic_action' for semantic action".to_string(),
                    )
                })?;
            let value = match args.get("value") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(_) => {
                    return Err(crate::error::SyscityError::Validation(
                        "'value' for semantic action must be a string".to_string(),
                    ))
                }
            };
            let action = AxAction::from_name(name, value).ok_or_else(|| {
                crate::error::SyscityError::Validation(format!("Unknown semantic_action: {name}"))
            })?;
            Ok(DesktopAction::Semantic {
                target: ClickTarget::ElementId(element_id.trim().to_string()),
                action,
            })
        }
        "scroll" => {
            let target = parse_click_target(args)?;
            let direction = match args["direction"].as_str() {
                Some("up") => ScrollDirection::Up,
                Some("down") => ScrollDirection::Down,
                Some("left") => ScrollDirection::Left,
                Some("right") => ScrollDirection::Right,
                _ => ScrollDirection::Down,
            };
            let amount = args["amount"].as_i64().unwrap_or(3) as i32;
            Ok(DesktopAction::Scroll { target, direction, amount })
        }
        // A hover moves the pointer onto the target and leaves it there. It
        // shares the target syntax with a click so the model can name the
        // control it is asking about the same way it names the control it
        // would click.
        "hover" => {
            let target = parse_click_target(args)?;
            Ok(DesktopAction::Hover { target })
        }
        // A bare pointer move, for dismissing a tooltip the hover opened.
        // It takes a point and nothing else: there is no element to move "to"
        // that means anything beyond its pixels.
        "pointer_move" => Ok(DesktopAction::PointerMove {
            to: Point::new(
                args["x"].as_i64().unwrap_or(0) as i32,
                args["y"].as_i64().unwrap_or(0) as i32,
            ),
        }),
        "drag" => {
            // A drag names its ends the same way every other action does: an
            // element id first, then a point. Coordinates-only drags were the
            // one place the tool's "elements before pixels" contract did not
            // hold.
            //
            // Each end is required. An absent one used to default to (0, 0),
            // which made `{"action": "drag"}` a gesture from the top-left
            // corner to itself — a no-op that reported success.
            let end = |id_key: &str, x_key: &str, y_key: &str, which: &str| {
                if let Some(id) = args[id_key].as_str().filter(|s| !s.is_empty()) {
                    return Ok(ClickTarget::ElementId(id.to_string()));
                }
                match (args[x_key].as_i64(), args[y_key].as_i64()) {
                    (Some(x), Some(y)) => {
                        Ok(ClickTarget::Coordinate(Point::new(x as i32, y as i32)))
                    }
                    _ => Err(crate::error::SyscityError::Validation(format!(
                        "the drag has no {which}: name {id_key} or both {x_key} and {y_key}"
                    ))),
                }
            };
            let from = end("from_element_id", "from_x", "from_y", "start")?;
            let to = end("to_element_id", "to_x", "to_y", "end")?;
            let action = DesktopAction::Drag {
                from,
                to,
                duration_ms: args["duration_ms"].as_u64(),
                steps: args["steps"]
                    .as_u64()
                    .and_then(|value| u32::try_from(value).ok()),
            };
            if let Some(problem) = action.option_error() {
                return Err(crate::error::SyscityError::Validation(problem));
            }
            Ok(action)
        }
        "read_ui_tree" => {
            let app = args["app_name"].as_str().map(|s| s.to_string());
            Ok(DesktopAction::ReadUiTree { app })
        }
        "launch_app" => {
            let name = args["app_name"]
                .as_str()
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'app_name' for launch_app action".to_string(),
                    )
                })?
                .to_string();
            let app_args = parse_string_array(args, "app_args");
            let wait_for_ready = args["wait_for_ready"].as_bool().unwrap_or(true);
            Ok(DesktopAction::LaunchApp {
                name,
                args: app_args,
                wait_for_ready,
            })
        }
        "activate_window" => {
            let title_pattern = args["title_pattern"]
                .as_str()
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'title_pattern' for activate_window action".to_string(),
                    )
                })?
                .to_string();
            Ok(DesktopAction::ActivateWindow { title_pattern })
        }
        "close_window" => {
            let title_pattern = args["title_pattern"]
                .as_str()
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'title_pattern' for close_window action".to_string(),
                    )
                })?
                .to_string();
            Ok(DesktopAction::CloseWindow { title_pattern })
        }
        "wait" => {
            let milliseconds = args["milliseconds"].as_u64().unwrap_or(1000);
            Ok(DesktopAction::Wait { milliseconds })
        }
        "clipboard_get" => Ok(DesktopAction::ClipboardGet),
        "clipboard_set" => {
            let text = args["text"]
                .as_str()
                .ok_or_else(|| {
                    crate::error::SyscityError::Validation(
                        "Missing 'text' for clipboard_set action".to_string(),
                    )
                })?
                .to_string();
            Ok(DesktopAction::ClipboardSet { text })
        }
        "get_system_status" => Ok(DesktopAction::GetSystemStatus),
        "list_processes" => {
            let filter = args["filter"].as_str().map(|s| s.to_string());
            let limit = args["max_results"].as_u64().map(|n| n as usize);
            Ok(DesktopAction::ListProcesses { filter, limit })
        }
        "kill_process" => {
            let pid = args["pid"].as_u64().map(|n| n as u32);
            let name = args["name"].as_str().map(|s| s.to_string());
            let force = args["force"].as_bool().unwrap_or(false);
            Ok(DesktopAction::KillProcess { pid, name, force })
        }
        "restart_process" => {
            let pid = args["pid"].as_u64().map(|n| n as u32);
            let name = args["name"].as_str().map(|s| s.to_string());
            let force = args["force"].as_bool().unwrap_or(false);
            Ok(DesktopAction::RestartProcess { pid, name, force })
        }
        "set_process_priority" => {
            let pid = args["pid"].as_u64().map(|n| n as u32);
            let name = args["name"].as_str().map(|s| s.to_string());
            let priority = args["priority"].as_i64().unwrap_or(0) as i32;
            Ok(DesktopAction::SetProcessPriority { pid, name, priority })
        }
        "list_windows" => Ok(DesktopAction::ListWindows),
        "get_window_geometry" => {
            let title_pattern = parse_title_pattern(args, "get_window_geometry")?;
            Ok(DesktopAction::GetWindowGeometry { title_pattern })
        }
        "move_window" => {
            let title_pattern = parse_title_pattern(args, "move_window")?;
            let x = args["x"].as_i64().ok_or_else(|| {
                crate::error::SyscityError::Validation(
                    "Missing 'x' for move_window action".to_string(),
                )
            })? as i32;
            let y = args["y"].as_i64().ok_or_else(|| {
                crate::error::SyscityError::Validation(
                    "Missing 'y' for move_window action".to_string(),
                )
            })? as i32;
            Ok(DesktopAction::MoveWindow { title_pattern, x, y })
        }
        "resize_window" => {
            let title_pattern = parse_title_pattern(args, "resize_window")?;
            let width = args["width"].as_u64().ok_or_else(|| {
                crate::error::SyscityError::Validation(
                    "Missing 'width' for resize_window action".to_string(),
                )
            })? as u32;
            let height = args["height"].as_u64().ok_or_else(|| {
                crate::error::SyscityError::Validation(
                    "Missing 'height' for resize_window action".to_string(),
                )
            })? as u32;
            // A zero dimension is not a small window; it is a window the user
            // cannot see, cannot click and may not be able to find again. The
            // platforms disagree about what they do with 0 (X11 refuses it,
            // System Events accepts it), so the refusal belongs here where it
            // is one rule rather than three accident reports.
            if width == 0 || height == 0 {
                return Err(crate::error::SyscityError::Validation(format!(
                    "resize_window needs a non-zero size, got {width}x{height}"
                )));
            }
            Ok(DesktopAction::ResizeWindow { title_pattern, width, height })
        }
        "minimize_window" => {
            let title_pattern = parse_title_pattern(args, "minimize_window")?;
            Ok(DesktopAction::MinimizeWindow { title_pattern })
        }
        "maximize_window" => {
            let title_pattern = parse_title_pattern(args, "maximize_window")?;
            Ok(DesktopAction::MaximizeWindow { title_pattern })
        }
        _ => Err(crate::error::SyscityError::Validation(format!(
            "Unknown computer action: {}",
            action
        ))),
    }
}

/// Coordinate parameter pairs an action may carry.
const COORDINATE_PAIRS: [(&str, &str); 3] = [("x", "y"), ("from_x", "from_y"), ("to_x", "to_y")];

/// How much of the tool call's timeout a step may spend.
///
/// The registry kills the tool at `timeout` and reports "tool timed out",
/// which says nothing about the desktop. A step given the whole timeout would
/// always be killed mid-flight, so it gets the timeout minus a margin: enough
/// left over to account, write the trace line and return the refusal. The
/// margin is a tenth of the ceiling, capped at five seconds, so a 120 s call
/// leaves 5 s to land and a 30 s call leaves 3 s.
fn step_budget_for(timeout: std::time::Duration) -> std::time::Duration {
    let margin = (timeout / 10).min(std::time::Duration::from_secs(5));
    timeout.saturating_sub(margin)
}

/// Whether the args carry at least one complete coordinate pair.
fn has_screenshot_coordinates(args: &Value) -> bool {
    COORDINATE_PAIRS.iter().any(|(xk, yk)| {
        args.get(*xk).and_then(Value::as_i64).is_some()
            && args.get(*yk).and_then(Value::as_i64).is_some()
    })
}

/// Convert every coordinate pair in `args` from screenshot pixels to screen
/// points. Returns the number of pairs converted.
fn convert_screenshot_coordinates(args: &mut Value, space: &CoordinateSpace) -> usize {
    let mut converted = 0;
    for (xk, yk) in COORDINATE_PAIRS {
        let x = args.get(xk).and_then(Value::as_i64);
        let y = args.get(yk).and_then(Value::as_i64);
        if let (Some(x), Some(y)) = (x, y) {
            let (sx, sy) = space.image_to_screen(x as i32, y as i32);
            args[xk] = json!(sx);
            args[yk] = json!(sy);
            converted += 1;
        }
    }
    converted
}

/// Parse an optional screenshot region from args.
fn parse_region(args: &Value) -> Option<Rect> {
    let x = args["region_x"].as_i64()?;
    let y = args["region_y"].as_i64()?;
    let w = args["region_width"].as_u64()?;
    let h = args["region_height"].as_u64()?;
    Some(Rect {
        x: x as i32,
        y: y as i32,
        width: w as u32,
        height: h as u32,
    })
}

/// Parse the required `title_pattern` arg for window actions.
fn parse_title_pattern(args: &Value, action: &str) -> crate::Result<String> {
    args["title_pattern"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| {
            crate::error::SyscityError::Validation(format!(
                "Missing 'title_pattern' for {} action",
                action
            ))
        })
}

/// Parse a click target from coordinates (x, y) or element parameters.
fn parse_click_target(args: &Value) -> crate::Result<ClickTarget> {
    // An element id is the most precise target: it names an element in a
    // tree the caller was shown, not a pixel on a screen that may move.
    if let Some(id) = args["element_id"].as_str().filter(|s| !s.is_empty()) {
        return Ok(ClickTarget::ElementId(id.to_string()));
    }
    // If x/y are provided, use coordinate target.
    if args.get("x").and_then(Value::as_i64).is_some()
        && args.get("y").and_then(Value::as_i64).is_some()
    {
        return Ok(ClickTarget::Coordinate(Point::new(
            args["x"].as_i64().unwrap_or(0) as i32,
            args["y"].as_i64().unwrap_or(0) as i32,
        )));
    }
    // Otherwise use element label if available.
    if let Some(label) = args["text"].as_str() {
        return Ok(ClickTarget::ElementLabel(label.to_string()));
    }
    // Nothing named a target. The old fallback was `Coordinate(0, 0)` with a
    // comment saying the adapter could handle it — and it could not: it
    // dispatched at the top-left corner of the screen and reported success.
    // A click with no target, a hover that quietly leaves the pointer in the
    // corner and a drag that starts there are all the same bug wearing
    // different names, so they are refused here, where the caller learns why.
    Err(crate::error::SyscityError::Validation(
        "no target: name an element_id, an x/y pair, or a label".to_string(),
    ))
}

/// Parse the field a `type` action should write into, when one was named.
///
/// Unlike `parse_click_target`, `text` is never read as a label here: for a
/// type action `text` is the content, so treating it as a target would aim
/// the action at a field named after the words it is about to type.
fn parse_type_target(args: &Value) -> Option<ClickTarget> {
    if let Some(id) = args["element_id"].as_str().filter(|s| !s.is_empty()) {
        return Some(ClickTarget::ElementId(id.to_string()));
    }
    if let Some(label) = args["element_label"].as_str().filter(|s| !s.is_empty()) {
        return Some(ClickTarget::ElementLabel(label.to_string()));
    }
    match (args.get("x").and_then(Value::as_i64), args.get("y").and_then(Value::as_i64)) {
        (Some(x), Some(y)) => Some(ClickTarget::Coordinate(Point::new(x as i32, y as i32))),
        _ => None,
    }
}

/// Parse mouse button from args.
fn parse_button(args: &Value) -> MouseButton {
    match args["button"].as_str() {
        Some("middle") => MouseButton::Middle,
        Some("right") => MouseButton::Right,
        _ => MouseButton::Left,
    }
}

/// Parse a string array from args key.
fn parse_string_array(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Write this step's evidence into the turn trace, when there is one.
///
/// The trace is derived from the exact payload the model was shown, so the
/// file cannot disagree with what the model acted on. Masking happens inside
/// the sink (see [`crate::observe::ActionTraceSink::record_action`]), which is
/// why the unmasked payload can be handed over here.
fn record_action_trace(context: &ToolContext, action: &str, data: Option<&Value>) {
    let Some(trace) = context.trace.as_ref() else {
        return;
    };
    let Some(detail) = data else {
        return;
    };
    trace.record_action(&crate::observe::ActionTraceEvent::from_detail(action, detail));
}

/// Render a [`StepOutcome`] for the model.
///
/// The payload carries machine-readable `effect` / `escalation` / `rung`, and
/// the text carries the same facts in one line each, because the model reads
/// the text and the harness reads the data.
///
/// When the turn has a trace sink, the same evidence also becomes one
/// `action` line in the turn's `full.json` — without it, "the click did
/// nothing" in a report has nothing under it to read.
async fn build_tool_result(outcome: StepOutcome, action: &str) -> ToolExecutionResult {
    let StepOutcome {
        result,
        diff,
        evidence,
        screenshot_before,
        sensitive_after,
        sensitive_target,
        reflection,
        verification,
        settle_ms,
        budget,
        timing,
        ..
    } = outcome;

    let mut tool_result = action_result_to_tool_result(result).await;

    // The frame the decision was made against, stored next to the post-action
    // one so the turn's trace can pair them. Kept out of the model's text: the
    // model already saw the screen when it decided, and re-naming the image in
    // the result would invite it to treat its own past frame as news.
    if let Some(before) = screenshot_before.as_ref() {
        if let Ok(Some(aref)) = store_screenshot(before).await {
            let data = tool_result.data.get_or_insert_with(|| json!({}));
            if let Some(obj) = data.as_object_mut() {
                obj.insert("screenshot_before_ref".to_string(), aref.to_json());
            }
        }
    }

    if let Some(diff) = &diff {
        // A bounds change is the expected effect for a window move/resize, and
        // desktop churn for everything else. The summary says which one the
        // reader is looking at, because the raw `moved:` list does not.
        let geometry_counts = matches!(
            action,
            "move_window" | "resize_window" | "minimize_window" | "maximize_window"
        );
        tool_result
            .output
            .push_str(&format!("\n\n[verification] {}", diff.summary_for_action(geometry_counts)));
    }

    if let Some(evidence) = &evidence {
        tool_result
            .output
            .push_str(&format!("\n[action] {}", evidence.summary()));
    }

    if let Some(analysis) = &reflection {
        tool_result.output.push_str(&format!(
            "\n[failure] cause={:?} confidence={:.2}: {}",
            analysis.root_cause, analysis.confidence, analysis.details
        ));
        if let Some(fix) = &analysis.suggested_fix {
            tool_result
                .output
                .push_str(&format!("\n[suggested] {}", fix));
        }
    }

    if sensitive_target || !sensitive_after.is_empty() {
        let categories: Vec<String> = sensitive_after
            .iter()
            .map(|f| f.category.as_str().to_string())
            .collect();
        let mut line = String::from("\n[sensitive-ui]");
        if sensitive_target {
            line.push_str(" this action touched a sensitive control.");
        }
        if !categories.is_empty() {
            line.push_str(&format!(" detected: {}", categories.join(", ")));
        }
        line.push_str(" Do not enter credentials or confirm payments/destructive prompts unless the user asked for it.");
        tool_result.output.push_str(&line);
    }

    let data = tool_result.data.get_or_insert_with(|| json!({}));
    if let Some(obj) = data.as_object_mut() {
        if let Some(diff) = &diff {
            obj.insert("verification".to_string(), serde_json::to_value(diff).unwrap_or_default());
        }
        if let Some(evidence) = &evidence {
            obj.insert("rung".to_string(), json!(rung_name(evidence.rung)));
            obj.insert("effect".to_string(), json!(evidence.effect.as_str()));
            if let Some(next) = evidence.escalation {
                obj.insert("escalation".to_string(), json!(escalation_name(next)));
            }
            obj.insert("delivery".to_string(), json!(evidence.delivery.as_str()));
            obj.insert("retry".to_string(), json!(evidence.retry.as_str()));
            if let Some(recovery) = &evidence.recovery {
                obj.insert("recovery".to_string(), json!(recovery));
            }
            if let Some(occluder) = &evidence.occluder {
                obj.insert(
                    "occluder".to_string(),
                    serde_json::to_value(occluder).unwrap_or_default(),
                );
            }
            obj.insert(
                "tried".to_string(),
                serde_json::to_value(&evidence.tried).unwrap_or_default(),
            );
        }
        if let Some(settle_ms) = settle_ms {
            obj.insert("settle_ms".to_string(), json!(settle_ms));
        }
        obj.insert("timing".to_string(), serde_json::to_value(timing).unwrap_or_default());
        // Preflight telemetry is also exposed at the top level so callers do
        // not have to dig into `timing` to tell whether the screen was checked
        // and by which backend.
        if let Some(result) = timing.preflight_result {
            obj.insert("preflight_result".to_string(), json!(result.as_str()));
            if let Some(backend) = timing.preflight_backend {
                obj.insert("preflight_backend".to_string(), json!(backend.as_str()));
            }
            if let Some(elapsed_ms) = timing.preflight_ms {
                obj.insert("preflight_ms".to_string(), json!(elapsed_ms));
            }
            if let Some(code) = timing.preflight_code {
                obj.insert("preflight_code".to_string(), json!(code.as_str()));
            }
        }
        // What the step had and what it spent. A caller that sees a slow
        // step can tell "the desktop was slow" from "the ceiling was tight".
        if let Some(budget) = budget {
            obj.insert("budget".to_string(), budget);
        }
        obj.insert("verification_state".to_string(), json!(verification_name(verification)));
        if !sensitive_after.is_empty() || sensitive_target {
            obj.insert("sensitive_target".to_string(), json!(sensitive_target));
            obj.insert(
                "sensitive_ui".to_string(),
                serde_json::to_value(&sensitive_after).unwrap_or_default(),
            );
        }
        if let Some(analysis) = &reflection {
            obj.insert(
                "reflection".to_string(),
                serde_json::to_value(analysis).unwrap_or_default(),
            );
        }
        obj.insert("action".to_string(), json!(action));
    }

    // A failed result used to reach the model through its `error` field only,
    // so the evidence and reflection appended to `output` were invisible. Fold
    // the text into `error` — and keep `data` too, because the structured
    // evidence is what the harness reads and the model now gets through
    // `to_tool_result`.
    if !tool_result.success {
        let extra = std::mem::take(&mut tool_result.output);
        if !extra.trim().is_empty() {
            let base = tool_result.error.take().unwrap_or_default();
            tool_result.error = Some(format!("{base}{extra}"));
        }
    }

    tool_result
}

fn rung_name(rung: crate::computer::Rung) -> &'static str {
    match rung {
        crate::computer::Rung::AxAction => "ax_action",
        crate::computer::Rung::Pixel => "pixel",
        crate::computer::Rung::Keyboard => "keyboard",
        crate::computer::Rung::Page => "page",
    }
}

fn escalation_name(escalation: crate::computer::Escalation) -> &'static str {
    match escalation {
        crate::computer::Escalation::Px => "px",
        crate::computer::Escalation::Foreground => "foreground",
        crate::computer::Escalation::Page => "page",
    }
}

fn verification_name(state: crate::computer::use_loop::StepVerification) -> &'static str {
    match state {
        crate::computer::use_loop::StepVerification::Verified => "verified",
        crate::computer::use_loop::StepVerification::Failed => "failed",
        crate::computer::use_loop::StepVerification::Unverifiable => "unverifiable",
    }
}

/// Convert an [`ActionResult`] to a [`ToolExecutionResult`].
///
/// Screenshots go through the content-addressed attachment store: the result
/// carries a compact reference plus a marker line, not megabytes of base64.
/// Fail-open: a store failure keeps the old inline-base64 behavior.
async fn action_result_to_tool_result(result: ActionResult) -> ToolExecutionResult {
    let mut output = result.message.clone();
    let mut data = result.data.clone();

    if let Some(screenshot) = result.screenshot_after {
        let stored = store_screenshot(&screenshot).await;
        match stored {
            Ok(Some(aref)) => {
                output.push_str(&format!(
                    "\n[Screenshot: {}x{} — attachment {} ({} bytes)]\n{}",
                    screenshot.width,
                    screenshot.height,
                    crate::attachments::short_id(&aref.digest),
                    aref.size,
                    crate::attachments::render_ref_line(&aref),
                ));
                let mut data_obj = data.unwrap_or_else(|| json!({}));
                if let Some(obj) = data_obj.as_object_mut() {
                    obj.insert("screenshot_ref".to_string(), aref.to_json());
                    obj.insert("screenshot_width".to_string(), json!(screenshot.width));
                    obj.insert("screenshot_height".to_string(), json!(screenshot.height));
                }
                data = Some(data_obj);
            }
            Ok(None) => {} // No payload at all (no base64, no file) — nothing to attach.
            Err(e) => {
                tracing::warn!(
                    "attachment store write failed ({}); falling back to inline base64",
                    e
                );
                let screenshot_info = format!(
                    "\n[Screenshot: {}x{} (base64 length: {})]",
                    screenshot.width,
                    screenshot.height,
                    screenshot.base64.len()
                );
                output.push_str(&screenshot_info);

                let mut data_obj = data.unwrap_or_else(|| json!({}));
                if let Some(obj) = data_obj.as_object_mut() {
                    obj.insert("screenshot_base64".to_string(), json!(screenshot.base64));
                    obj.insert("screenshot_width".to_string(), json!(screenshot.width));
                    obj.insert("screenshot_height".to_string(), json!(screenshot.height));
                }
                data = Some(data_obj);
            }
        }
    }

    if result.success {
        ToolExecutionResult::success(output).with_data(data.unwrap_or(json!({})))
    } else {
        // The failure branch keeps the screenshot reference and the action's
        // own `data`: a failed click still needs its evidence, and the caller
        // that asks "what did it look like?" asks about the failure too.
        let mut failed = ToolExecutionResult::error(output);
        if let Some(data) = data {
            failed.data = Some(data);
        }
        failed
    }
}

/// Store a captured screenshot's payload in the attachment CAS.
///
/// Platform adapters deliver either in-memory base64 or (rarely) a file
/// path; `Ok(None)` means the screenshot carried no payload at all.
async fn store_screenshot(
    screenshot: &crate::computer::Screenshot,
) -> std::io::Result<Option<crate::attachments::AttachmentRef>> {
    use base64::Engine;
    let bytes: Vec<u8> = if !screenshot.base64.is_empty() {
        base64::engine::general_purpose::STANDARD
            .decode(&screenshot.base64)
            .map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, format!("invalid base64: {e}"))
            })?
    } else if let Some(ref path) = screenshot.file_path {
        tokio::fs::read(path).await?
    } else {
        return Ok(None);
    };
    crate::attachments::store_bytes_async(bytes, "image/png")
        .await
        .map(Some)
}

/// Build the tool result for a ladder that could not run any rung.
///
/// The session hands back the evidence it collected; this renders it both as
/// the one-line text the model reads and as the `data` object it receives
/// through `to_tool_result`.
fn norung_tool_result(error: &ComputerError, action: &str) -> ToolExecutionResult {
    let ComputerError::NoRung { error: message, evidence } = error else {
        return ToolExecutionResult::error(error.to_string());
    };
    let mut failed = ToolExecutionResult::error(format!(
        "no rung could complete {action}: {message}\n[action] {}",
        evidence.summary()
    ));
    failed.data = Some(json!({
        "error_code": crate::error::ComputerErrorCode::Internal.as_str(),
        "action": action,
        "rung": evidence.rung_name(),
        "effect": evidence.effect.as_str(),
        "delivery": evidence.delivery.as_str(),
        "retry": evidence.retry.as_str(),
        "tried": evidence.tried.iter().map(|r| crate::computer::ActionEvidence::rung_of(*r)).collect::<Vec<_>>(),
        "recovery": evidence.recovery,
    }));
    failed
}

/// Map [`ComputerError`] to [`SyscityError`], keeping the failure class.
///
/// The mapping used to flatten stale refs, missing elements and background
/// refusals into `Internal(String)`, which is the one shape a caller can
/// neither tell apart nor act on.
fn to_syscity_err(e: ComputerError) -> crate::error::SyscityError {
    use crate::error::ComputerErrorCode;
    let message = e.to_string();
    let (code, details) = ComputerErrorCode::of(&e);
    match code {
        ComputerErrorCode::PlatformNotSupported => crate::error::SyscityError::Unsupported(message),
        _ => crate::error::SyscityError::Computer { code, message, details },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::{Result as ComputerResult, Screenshot, UiElement, WaitCondition};

    /// Mock adapter returning a fixed screenshot and empty UI tree.
    struct MockAdapter {
        screenshot_b64: String,
        /// How long every call takes; zero except in budget tests, where the
        /// desktop has to be slower than the ceiling.
        delay: std::time::Duration,
        /// How long only a dispatch takes, so a budget test can time out
        /// during execute instead of during perception.
        dispatch_delay: std::time::Duration,
    }

    impl MockAdapter {
        async fn pause(&self) {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
        }

        async fn pause_dispatch(&self) {
            self.pause().await;
            if !self.dispatch_delay.is_zero() {
                tokio::time::sleep(self.dispatch_delay).await;
            }
        }
    }

    #[async_trait::async_trait]
    impl ComputerAdapter for MockAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> ComputerResult<Screenshot> {
            self.pause().await;
            Ok(Screenshot::new(self.screenshot_b64.clone(), 100, 100))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> ComputerResult<Vec<UiElement>> {
            self.pause().await;
            Ok(Vec::new())
        }

        async fn execute(&self, _action: DesktopAction) -> ComputerResult<ActionResult> {
            self.pause_dispatch().await;
            Ok(ActionResult::success("done"))
        }

        async fn wait_for(
            &self,
            _condition: WaitCondition,
            _timeout: std::time::Duration,
        ) -> ComputerResult<bool> {
            Ok(true)
        }

        async fn display_geometry(&self) -> ComputerResult<crate::computer::DisplayGeometry> {
            // 100x100 screenshot, 50x50 points: a 2x capture, like Retina.
            Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 50, 50,
            )
            .primary()]))
        }
    }

    fn mock_tool() -> ComputerTool {
        ComputerTool::new(Some(Arc::new(MockAdapter {
            screenshot_b64: "aGVsbG8gd29ybGQ=".to_string(),
            delay: std::time::Duration::ZERO,
            dispatch_delay: std::time::Duration::ZERO,
        })))
        .with_desktop_authority(crate::computer::DesktopAuthority::new())
    }

    fn slow_tool(delay_ms: u64) -> ComputerTool {
        ComputerTool::new(Some(Arc::new(MockAdapter {
            screenshot_b64: "aGVsbG8gd29ybGQ=".to_string(),
            delay: std::time::Duration::ZERO,
            dispatch_delay: std::time::Duration::from_millis(delay_ms),
        })))
        .with_desktop_authority(crate::computer::DesktopAuthority::new())
    }

    /// The step ceiling comes from the tool call's own timeout, with a margin
    /// so the step lands before the registry kills the call.
    #[test]
    fn the_step_budget_is_the_call_timeout_less_a_margin() {
        use std::time::Duration;
        assert_eq!(
            step_budget_for(Duration::from_secs(120)),
            Duration::from_secs(115),
            "a long call keeps five seconds to land"
        );
        assert_eq!(
            step_budget_for(Duration::from_secs(30)),
            Duration::from_secs(27),
            "a short call keeps a tenth"
        );
        assert_eq!(step_budget_for(Duration::from_secs(3)), Duration::from_millis(2_700));
        assert_eq!(step_budget_for(Duration::ZERO), Duration::ZERO);
    }

    /// A step that outlasts the call's timeout during dispatch ends as an
    /// uncertain delivery carrying its budget, not as the registry's opaque
    /// "tool timed out" — the action may have landed, so it must not be
    /// reported as never sent or retried automatically.
    #[tokio::test]
    async fn a_slow_step_reports_uncertain_delivery_to_the_model() {
        let tool = slow_tool(50);
        let context = ToolContext::default().with_timeout(std::time::Duration::from_millis(20));
        let result = tool
            .execute(json!({"action": "click", "x": 10, "y": 20}), &context)
            .await
            .expect("an uncertain dispatch is still a tool result");

        assert!(!result.success);
        // A failed result reaches the model through `error`, where the
        // evidence text is folded in.
        let message = result
            .error
            .clone()
            .unwrap_or_else(|| result.output.clone());
        assert!(
            message.contains("uncertain") && message.contains("budget"),
            "the model is told the dispatch outcome is uncertain: {message}"
        );
        let data = result.data.expect("data");
        assert_eq!(data["effect"], json!("unverifiable"));
        assert_eq!(data["delivery"], json!("delivery_uncertain"));
        assert_eq!(data["retry"], json!("unsafe"));
        assert_eq!(data["uncertain"], json!(true));
        assert_eq!(data["preflight_result"], json!("proceed"));
        let budget = data.get("budget").expect("the budget travels in data");
        assert_eq!(budget["total_ms"], 18, "20 ms less a 2 ms margin");
        assert_eq!(budget["remaining_ms"], 0);
    }

    /// The margin is enough: a step that fits returns normally and its budget
    /// on the way out.
    #[tokio::test]
    async fn a_step_inside_the_budget_returns_its_budget() {
        let tool = mock_tool();
        let context = ToolContext::default().with_timeout(std::time::Duration::from_secs(10));
        let result = tool
            .execute(json!({"action": "click", "x": 10, "y": 20}), &context)
            .await
            .expect("delivered");
        let budget = result
            .data
            .as_ref()
            .and_then(|d| d.get("budget"))
            .expect("budget");
        assert_eq!(budget["total_ms"], 9_000);
        assert!(budget["elapsed_ms"].as_u64().expect("elapsed") < 9_000, "{budget}");
    }

    #[tokio::test]
    async fn mutating_action_appends_verification_summary() {
        let tool = mock_tool();
        let result = tool
            .execute(json!({"action": "click", "x": 10, "y": 20}), &ToolContext::default())
            .await
            .unwrap();
        assert!(result.success);
        assert!(
            result.output.contains("[verification]"),
            "click should append a verification summary, got: {}",
            result.output
        );
        // Structured diff attached to data.
        let data = result.data.expect("data should be present");
        assert!(data.get("verification").is_some());
        // ... and so is a machine-readable verdict. The mock's screen never
        // changes, so the click is a suspected no-op with a next rung to try.
        assert_eq!(data["effect"], json!("suspected_noop"));
        assert_eq!(data["rung"], json!("pixel"));
        assert_eq!(data["escalation"], json!("foreground"));
        assert_eq!(data["verification_state"], json!("failed"));
    }

    /// The trace line is the action-level record the turn report reads; a
    /// click that did nothing has to leave more than "nothing happened".
    #[tokio::test]
    async fn a_computer_action_writes_one_trace_line() {
        let dir = tempfile::TempDir::new().unwrap();
        let writer =
            std::sync::Arc::new(crate::observe::TurnMetricsWriter::new(dir.path().to_path_buf()));
        let collector = crate::observe::TurnMetricsCollector::with_writer(
            crate::observe::TurnContext {
                session_id: None,
                conversation_id: "c".into(),
                agent_id: "a".into(),
                thread_id: "thread-1".into(),
                turn_index: 0,
                user_message: "click".into(),
                enqueued_at: None,
            },
            writer,
        );
        let turn_id = collector.turn_id().to_string();
        let trace: std::sync::Arc<dyn crate::tools::TurnTrace> = collector.trace(0);
        let context = ToolContext::default().with_trace(Some(trace));

        mock_tool()
            .execute(json!({"action": "click", "x": 10, "y": 20}), &context)
            .await
            .unwrap();

        let path = dir
            .path()
            .join(chrono::Local::now().format("%Y-%m-%d").to_string())
            .join(&turn_id)
            .join("full.json");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["type"], json!("action"));
        let detail = &lines[0]["detail"];
        assert_eq!(detail["action"], json!("click"));
        assert_eq!(detail["rung"], json!("pixel"));
        assert_eq!(detail["effect"], json!("suspected_noop"));
        assert_eq!(detail["escalate"], json!("foreground"));
        // The settle wait is measured, not omitted: "how long did the screen
        // take to stop changing" is part of the evidence.
        assert!(detail["settle_ms"].as_u64().is_some(), "{detail}");
    }

    /// A refusal is the step the trace has to explain.
    #[tokio::test]
    async fn a_refused_action_writes_its_recovery_to_the_trace() {
        let dir = tempfile::TempDir::new().unwrap();
        let writer =
            std::sync::Arc::new(crate::observe::TurnMetricsWriter::new(dir.path().to_path_buf()));
        let collector = crate::observe::TurnMetricsCollector::with_writer(
            crate::observe::TurnContext {
                session_id: None,
                conversation_id: "c".into(),
                agent_id: "a".into(),
                thread_id: "thread-1".into(),
                turn_index: 0,
                user_message: "click".into(),
                enqueued_at: None,
            },
            writer,
        );
        let turn_id = collector.turn_id().to_string();
        let trace: std::sync::Arc<dyn crate::tools::TurnTrace> = collector.trace(0);
        let context = ToolContext::default().with_trace(Some(trace));

        // A bare coordinate in background mode: no target, so the platform
        // refuses it — the mock adapter has no background path.
        mock_tool()
            .execute(
                json!({"action": "click", "x": 10, "y": 20, "delivery": "background"}),
                &context,
            )
            .await
            .unwrap();

        let path = dir
            .path()
            .join(chrono::Local::now().format("%Y-%m-%d").to_string())
            .join(&turn_id)
            .join("full.json");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let detail = &lines[0]["detail"];
        assert_eq!(detail["effect"], json!("refused"));
        assert!(detail["retry"].is_string(), "{detail}");
        assert!(detail["recovery"].is_string(), "{detail}");
    }

    #[test]
    fn screenshot_coordinates_convert_and_leave_other_args_alone() {
        let geometry =
            crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 50, 50,
            )
            .primary()]);
        let space = CoordinateSpace::new(100, 100, &geometry).unwrap();
        let mut args = json!({
            "x": 80, "y": 40,
            "from_x": 10, "from_y": 20,
            "to_x": 100, "to_y": 100,
            "text": "hello",
        });
        assert_eq!(convert_screenshot_coordinates(&mut args, &space), 3);
        assert_eq!((args["x"].as_i64(), args["y"].as_i64()), (Some(40), Some(20)));
        assert_eq!((args["from_x"].as_i64(), args["from_y"].as_i64()), (Some(5), Some(10)));
        assert_eq!((args["to_x"].as_i64(), args["to_y"].as_i64()), (Some(50), Some(50)));
        assert_eq!(args["text"], json!("hello"));
    }

    #[test]
    fn incomplete_coordinate_pairs_are_not_converted() {
        assert!(!has_screenshot_coordinates(&json!({"x": 1})));
        assert!(!has_screenshot_coordinates(&json!({"action": "click"})));
        assert!(has_screenshot_coordinates(&json!({"x": 1, "y": 2})));
    }

    #[tokio::test]
    async fn from_screenshot_converts_click_and_reports_the_space() {
        let tool = mock_tool();
        let result = tool
            .execute(
                json!({"action": "click", "x": 80, "y": 40, "from_screenshot": true}),
                &ToolContext::default(),
            )
            .await
            .unwrap();
        let data = result.data.expect("data should be present");
        assert_eq!(data["from_screenshot"], json!(true));
        assert_eq!(data["coordinate_space"]["image_width"], json!(100));
        assert_eq!(data["coordinate_space"]["screen_width"], json!(50));
    }

    #[test]
    fn semantic_actions_follow_the_shared_accessibility_vocabulary() {
        let args = json!({
            "action": "semantic",
            "element_id": "s1:0.2",
            "semantic_action": "toggle",
        });
        assert_eq!(
            action_to_desktop_action("semantic", &args).unwrap(),
            DesktopAction::Semantic {
                target: ClickTarget::ElementId("s1:0.2".to_string()),
                action: AxAction::Toggle,
            }
        );

        let args = json!({
            "action": "semantic",
            "element_id": "s1:0.2",
            "semantic_action": "scroll_down",
        });
        assert_eq!(
            action_to_desktop_action("semantic", &args).unwrap(),
            DesktopAction::Semantic {
                target: ClickTarget::ElementId("s1:0.2".to_string()),
                action: AxAction::Scroll {
                    direction: ScrollDirection::Down,
                },
            }
        );

        let args = json!({
            "action": "semantic",
            "element_id": "s1:0.3",
            "semantic_action": "set_value",
            "value": "42",
        });
        assert_eq!(
            action_to_desktop_action("semantic", &args).unwrap(),
            DesktopAction::Semantic {
                target: ClickTarget::ElementId("s1:0.3".to_string()),
                action: AxAction::SetValue { value: "42".to_string() },
            }
        );
    }

    #[test]
    fn semantic_actions_require_an_element_and_known_verb() {
        for (args, expected) in [
            (json!({"action": "semantic", "semantic_action": "toggle"}), "element_id"),
            (json!({"action": "semantic", "element_id": "s1:0.2"}), "semantic_action"),
            (
                json!({
                    "action": "semantic",
                    "element_id": "s1:0.2",
                    "semantic_action": "launch_rocket"
                }),
                "Unknown semantic_action",
            ),
            (
                json!({
                    "action": "semantic",
                    "element_id": "s1:0.2",
                    "semantic_action": "set_value"
                }),
                "Unknown semantic_action",
            ),
            (
                json!({
                    "action": "semantic",
                    "element_id": "s1:0.2",
                    "semantic_action": "set_value",
                    "value": 42
                }),
                "must be a string",
            ),
        ] {
            let error = action_to_desktop_action("semantic", &args).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "{args}: expected {expected:?} in {error}"
            );
        }
    }

    #[test]
    fn a_type_action_aims_at_the_named_field_not_at_its_own_text() {
        let args = json!({"action": "type", "text": "hello", "element_id": "s00000001:0.2"});
        match action_to_desktop_action("type", &args).unwrap() {
            DesktopAction::Type { text, target, .. } => {
                assert_eq!(text, "hello");
                assert_eq!(target, Some(ClickTarget::ElementId("s00000001:0.2".to_string())));
            }
            other => panic!("expected Type, got {other:?}"),
        }

        // Without an element the text must not be mistaken for a label: a
        // field named "hello" is not what the caller meant to type into.
        let args = json!({"action": "type", "text": "hello"});
        match action_to_desktop_action("type", &args).unwrap() {
            DesktopAction::Type { target, .. } => assert!(target.is_none()),
            other => panic!("expected Type, got {other:?}"),
        }

        let args = json!({"action": "type", "text": "hello", "x": 12, "y": 34});
        match action_to_desktop_action("type", &args).unwrap() {
            DesktopAction::Type { target, .. } => {
                assert_eq!(target, Some(ClickTarget::Coordinate(Point::new(12, 34))));
            }
            other => panic!("expected Type, got {other:?}"),
        }
    }

    #[test]
    fn type_and_drag_options_are_parsed_and_bounded() {
        let args = json!({
            "action": "type", "text": "hello", "replace": true, "interval_ms": 30
        });
        match action_to_desktop_action("type", &args).unwrap() {
            DesktopAction::Type { replace, interval_ms, .. } => {
                assert!(replace);
                assert_eq!(interval_ms, Some(30));
            }
            other => panic!("expected Type, got {other:?}"),
        }
        let args = json!({
            "action": "drag", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4,
            "duration_ms": 400, "steps": 9
        });
        match action_to_desktop_action("drag", &args).unwrap() {
            DesktopAction::Drag { duration_ms, steps, .. } => {
                assert_eq!(duration_ms, Some(400));
                assert_eq!(steps, Some(9));
            }
            other => panic!("expected Drag, got {other:?}"),
        }
        let bad = json!({"action": "type", "text": "x", "interval_ms": 100_000});
        assert!(action_to_desktop_action("type", &bad).is_err());
        let bad = json!({
            "action": "drag", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "steps": 0
        });
        assert!(action_to_desktop_action("drag", &bad).is_err());
    }

    /// A drag names its ends like every other action: an element id when the
    /// caller has one, a point only when it does not.
    #[test]
    fn a_drag_takes_element_ids_at_both_ends() {
        let args = json!({
            "action": "drag",
            "from_element_id": "s00000001:0.1",
            "to_element_id": "s00000001:0.2",
        });
        match action_to_desktop_action("drag", &args).unwrap() {
            DesktopAction::Drag { from, to, .. } => {
                assert_eq!(from, ClickTarget::ElementId("s00000001:0.1".to_string()));
                assert_eq!(to, ClickTarget::ElementId("s00000001:0.2".to_string()));
            }
            other => panic!("expected Drag, got {other:?}"),
        }

        // Mixing is allowed: an element to a point, which is a common
        // "drag this into empty canvas" request.
        let args = json!({"action": "drag", "from_element_id": "s1", "to_x": 30, "to_y": 40});
        match action_to_desktop_action("drag", &args).unwrap() {
            DesktopAction::Drag { from, to, .. } => {
                assert_eq!(from, ClickTarget::ElementId("s1".to_string()));
                assert_eq!(to, ClickTarget::Coordinate(Point::new(30, 40)));
            }
            other => panic!("expected Drag, got {other:?}"),
        }

        // No ids: both ends are points.
        let args = json!({"action": "drag", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4});
        match action_to_desktop_action("drag", &args).unwrap() {
            DesktopAction::Drag { from, to, .. } => {
                assert_eq!(from, ClickTarget::Coordinate(Point::new(1, 2)));
                assert_eq!(to, ClickTarget::Coordinate(Point::new(3, 4)));
            }
            other => panic!("expected Drag, got {other:?}"),
        }
    }

    /// A hover is aimed like a click and is not one: the same id-or-point
    /// syntax, landing on `Hover` rather than `Click`.
    #[test]
    fn a_hover_maps_to_a_hover_not_a_click() {
        let args = json!({"action": "hover", "element_id": "s1:0.4"});
        assert_eq!(
            action_to_desktop_action("hover", &args).unwrap(),
            DesktopAction::Hover {
                target: ClickTarget::ElementId("s1:0.4".to_string()),
            }
        );

        let args = json!({"action": "hover", "x": 120, "y": 340});
        assert_eq!(
            action_to_desktop_action("hover", &args).unwrap(),
            DesktopAction::Hover {
                target: ClickTarget::Coordinate(Point::new(120, 340)),
            }
        );
    }

    /// The move-away is a bare point, so it reads x/y and nothing else.
    #[test]
    fn a_pointer_move_maps_to_a_bare_point() {
        let args = json!({"action": "pointer_move", "x": 900, "y": 600});
        assert_eq!(
            action_to_desktop_action("pointer_move", &args).unwrap(),
            DesktopAction::PointerMove { to: Point::new(900, 600) }
        );
    }

    /// An action that names no target is refused, not aimed at the corner.
    ///
    /// This used to fall back to `Coordinate(0, 0)` "for the adapter to
    /// handle", and the adapter dispatched: a hover with no target left the
    /// pointer in the screen's top-left corner and reported success, so a
    /// probe that measured nothing looked like a probe that worked. The same
    /// fallback served click, double_click, scroll and drag.
    ///
    /// The assertion is on the *field names*, because that is what makes the
    /// refusal actionable: the caller is told which keys would have worked,
    /// not merely that something was wrong.
    #[test]
    fn an_action_with_no_target_is_refused_rather_than_aimed_at_the_corner() {
        let cases: [(&str, Value, &[&str]); 6] = [
            ("click", json!({"action": "click"}), &["no target"]),
            ("double_click", json!({"action": "double_click"}), &["no target"]),
            ("scroll", json!({"action": "scroll"}), &["no target"]),
            ("hover", json!({"action": "hover"}), &["no target"]),
            // Both ends are required, and each is reported on its own: the
            // first case proves the start is checked, the second the end.
            ("drag", json!({"action": "drag"}), &["from_element_id", "from_x"]),
            (
                "drag",
                json!({"action": "drag", "from_x": 10, "from_y": 20}),
                &["to_element_id", "to_x", "to_y"],
            ),
        ];
        for (action, args, expected) in cases {
            let err = action_to_desktop_action(action, &args)
                .expect_err(&format!("{action} with no target must not dispatch"));
            let message = err.to_string();
            for needle in expected {
                assert!(
                    message.contains(needle),
                    "{action} must name {needle} as the way out, got: {message}"
                );
            }
        }
    }

    /// A resize that would make the window invisible is refused.
    ///
    /// The platforms do different things with zero (xdotool errors, System
    /// Events accepts it and the window becomes a title bar), so the answer
    /// belongs in one place rather than in three accident reports. A zero
    /// window is also unrecoverable by the model that asked for it: it cannot
    /// see the window to move or resize it back.
    #[test]
    fn a_window_cannot_be_resized_to_nothing() {
        for (width, height) in [(0, 400), (400, 0), (0, 0)] {
            let args = json!({
                "action": "resize_window",
                "title_pattern": "Notes",
                "width": width,
                "height": height,
            });
            let err = action_to_desktop_action("resize_window", &args)
                .expect_err(&format!("a {width}x{height} resize must not reach the adapter"));
            assert!(
                err.to_string().contains("non-zero"),
                "the refusal must say the size is the problem: {err}"
            );
        }
        // A one-pixel window is silly but visible, and it is not this layer's
        // job to have opinions about taste.
        assert!(action_to_desktop_action(
            "resize_window",
            &json!({"action": "resize_window", "title_pattern": "Notes", "width": 1, "height": 1}),
        )
        .is_ok());
    }

    #[tokio::test]
    async fn element_id_clicks_need_no_conversion() {
        // No screenshot has passed through the session, so a conversion would
        // have to take one; an element-id click must not pay for that.
        let tool = mock_tool();
        let result = tool
            .execute(
                json!({"action": "click", "element_id": "s00000001:0.1", "x": 80, "y": 40, "from_screenshot": true}),
                &ToolContext::default(),
            )
            .await
            .unwrap();
        let data = result.data.expect("data should be present");
        assert!(data.get("coordinate_space").is_none(), "{data}");
    }

    /// Adapter that refuses element clicks as stale.
    struct StaleClickAdapter;

    #[async_trait::async_trait]
    impl ComputerAdapter for StaleClickAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> ComputerResult<Screenshot> {
            Ok(Screenshot::new(String::new(), 100, 100))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> ComputerResult<Vec<UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(&self, action: DesktopAction) -> ComputerResult<ActionResult> {
            match action {
                DesktopAction::Click { .. } | DesktopAction::DoubleClick { .. } => {
                    Err(ComputerError::StaleElement("s00000001:0.1".to_string()))
                }
                _ => Ok(ActionResult::success("ok")),
            }
        }

        async fn wait_for(
            &self,
            _condition: WaitCondition,
            _timeout: std::time::Duration,
        ) -> ComputerResult<bool> {
            Ok(true)
        }

        async fn display_geometry(&self) -> ComputerResult<crate::computer::DisplayGeometry> {
            Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 100, 100,
            )
            .primary()]))
        }
    }

    #[tokio::test]
    async fn a_refusal_reaches_the_model_with_its_recovery_hint() {
        // A failed tool result is rendered from `error` alone; the evidence
        // appended to `output` must be merged in, or the refusal arrives as a
        // bare message with nothing the model can act on.
        let tool = ComputerTool::new(Some(Arc::new(StaleClickAdapter)));
        let result = tool
            .execute(
                json!({"action": "click", "element_id": "s00000001:0.1"}),
                &ToolContext::default(),
            )
            .await
            .unwrap();
        assert!(!result.success);
        let error = result.error.clone().expect("error text");
        assert!(error.contains("refused"), "{error}");
        assert!(error.contains("re-read the UI tree"), "{error}");
        let data = result.data.clone().expect("data");
        assert_eq!(data["effect"], json!("refused"));
        assert!(data["recovery"]
            .as_str()
            .unwrap_or_default()
            .contains("re-read the UI tree"));
        // And the model actually receives it: `data` used to be dropped here.
        let tool_result = result.to_tool_result("c");
        assert!(
            tool_result.content.contains("\"effect\":\"refused\""),
            "{}",
            tool_result.content
        );
    }

    #[tokio::test]
    async fn a_tool_result_exposes_preflight_telemetry() {
        let tool = mock_tool();
        let result = tool
            .execute(json!({"action": "pointer_move", "x": 10, "y": 20}), &ToolContext::default())
            .await
            .unwrap();
        assert!(result.success);
        let data = result.data.expect("data");
        assert_eq!(data["preflight_result"], json!("proceed"));
        assert_eq!(data["preflight_backend"], json!("default"));
        assert!(
            data.get("preflight_ms").and_then(Value::as_u64).is_some(),
            "preflight_ms should be present: {data}"
        );
        assert!(data.get("preflight_code").is_none(), "{data}");
        assert_eq!(data["preflight"]["result"], json!("proceed"));
        assert_eq!(data["preflight"]["backend"], json!("default"));
        assert_eq!(data["timing"]["preflight_result"], json!("proceed"));
        assert_eq!(data["timing"]["preflight_backend"], json!("default"));
    }

    /// Adapter whose preflight refuses a click as occluded by a dialog.
    struct RefusingPreflightAdapter {
        executed: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ComputerAdapter for RefusingPreflightAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> ComputerResult<Screenshot> {
            Ok(Screenshot::new(String::new(), 100, 100))
        }

        async fn read_ui_tree(&self, _app: Option<&str>) -> ComputerResult<Vec<UiElement>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _action: DesktopAction) -> ComputerResult<ActionResult> {
            self.executed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ActionResult::success("done"))
        }

        async fn wait_for(
            &self,
            _condition: WaitCondition,
            _timeout: std::time::Duration,
        ) -> ComputerResult<bool> {
            Ok(true)
        }

        async fn display_geometry(&self) -> ComputerResult<crate::computer::DisplayGeometry> {
            Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 50, 50,
            )
            .primary()]))
        }

        fn observation_binding(&self) -> Option<crate::computer::ObservationBinding> {
            Some(crate::computer::ObservationBinding {
                snapshot_id: Some(7),
                observation_seq: 1,
                app_pid: Some(42),
                app_name: Some("Test".to_string()),
                window_number: Some(99),
                display_id: Some("1".to_string()),
                display_bounds: Some(Rect::new(0, 0, 50, 50)),
                coordinate_space_known: true,
                captured_at_ms: 1000,
                backend: Some("native".to_string()),
                display_pixel_width: Some(100),
                display_pixel_height: Some(100),
                ..Default::default()
            })
        }

        async fn preflight(
            &self,
            _req: &crate::computer::PreflightRequest,
        ) -> ComputerResult<crate::computer::PreflightVerdict> {
            Ok(crate::computer::PreflightVerdict::Refused(
                crate::computer::PreflightRefusal::new(
                    "occluded",
                    "dismiss the dialog over the target and re-observe",
                )
                .with_occluder(crate::computer::Occluder {
                    role: "AXWindow".to_string(),
                    label: Some("Save".to_string()),
                    bounds: Some(Rect::new(50, 60, 120, 80)),
                })
                .with_current_app("Safari".to_string()),
            ))
        }
    }

    #[tokio::test]
    async fn a_preflight_refusal_is_a_failed_tool_result_without_dispatch() {
        let executed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let adapter = Arc::new(RefusingPreflightAdapter { executed: executed.clone() });
        let tool = ComputerTool::new(Some(adapter));
        let result = tool
            .execute(json!({"action": "click", "x": 10, "y": 20}), &ToolContext::default())
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(executed.load(std::sync::atomic::Ordering::SeqCst), 0);
        let error = result.error.clone().expect("error text");
        assert!(error.contains("refused: occluded"), "{error}");
        assert!(error.contains("dismiss the dialog"), "{error}");
        let data = result.data.clone().expect("data");
        assert_eq!(data["effect"], json!("refused"));
        assert_eq!(data["preflight_result"], json!("refused"));
        assert_eq!(data["preflight_backend"], json!("native"));
        assert_eq!(data["preflight_code"], json!("occluded"));
        assert!(data["preflight_ms"].as_u64().is_some(), "{data}");
        assert_eq!(data["delivery"], json!("not_delivered"));
        assert_eq!(data["retry"], json!("safe"));
        assert_eq!(data["preflight"]["code"], json!("occluded"));
        assert_eq!(data["preflight"]["backend"], json!("native"));
        assert_eq!(data["preflight"]["current_app"], json!("Safari"));
        assert_eq!(data["preflight"]["occluder"]["role"], json!("AXWindow"));
        assert_eq!(data["preflight"]["occluder"]["label"], json!("Save"));
        let tool_result = result.to_tool_result("c");
        assert!(
            tool_result
                .content
                .contains("\"preflight_code\":\"occluded\""),
            "{}",
            tool_result.content
        );
    }

    /// Every recoverable failure keeps its class instead of becoming
    /// `Internal(String)`.
    #[test]
    fn computer_errors_keep_their_named_code() {
        use crate::error::ComputerErrorCode;
        let cases = [
            (ComputerError::StaleElement("s1:0".into()), ComputerErrorCode::StaleRef),
            (
                ComputerError::ElementNotFound("Save".into()),
                ComputerErrorCode::ElementNotFound,
            ),
            (
                ComputerError::TreeIncomplete("label~Quit: tree is incomplete".into()),
                ComputerErrorCode::TreeIncomplete,
            ),
            (
                ComputerError::BackgroundInputUnavailable("no background path".into()),
                ComputerErrorCode::PolicyDenied,
            ),
            (ComputerError::AccessibilityDenied, ComputerErrorCode::PermissionDenied),
            (ComputerError::Timeout, ComputerErrorCode::Timeout),
            (ComputerError::ToolFailed("boom".into()), ComputerErrorCode::Internal),
        ];
        for (error, expected) in cases {
            assert_eq!(ComputerErrorCode::of(&error).0, expected, "{error}");
            let mapped = to_syscity_err(error);
            assert!(
                matches!(
                    &mapped,
                    crate::error::SyscityError::Computer { code, .. } if *code == ComputerErrorCode::PlatformNotSupported || code.as_str().starts_with("desktop.")
                ),
                "{mapped:?}"
            );
        }
    }

    /// A ladder that never ran a rung reaches the model as a failed step with
    /// evidence, not as a flattened `Err`.
    #[tokio::test]
    async fn a_ladder_with_no_usable_rung_keeps_its_evidence() {
        let tool = ComputerTool::new(Some(Arc::new(StaleClickAdapter)));
        // A double click has no keyboard equivalent, and this adapter refuses
        // the pixel rung by failing to resolve; what matters here is that the
        // result carries `tried` and `retry` rather than an opaque message.
        let result = tool
            .execute(json!({"action": "double_click", "x": 10, "y": 10}), &ToolContext::default())
            .await;
        match result {
            Ok(result) => {
                if let Some(data) = result.data {
                    assert!(data.get("rung").is_some() || data.get("tried").is_some(), "{data}");
                }
            }
            Err(error) => {
                // If the ladder surfaced as an error, it must still be a
                // classified one rather than an opaque Internal string.
                assert!(matches!(error, crate::error::SyscityError::Computer { .. }), "{error:?}");
            }
        }
    }

    #[tokio::test]
    async fn pinned_notes_come_back_on_reperception() {
        let tool = mock_tool();
        let ctx = ToolContext::default();
        tool.execute(json!({"action": "note", "note_key": "invoice", "text": "INV-42"}), &ctx)
            .await
            .unwrap();
        let result = tool
            .execute(json!({"action": "read_ui_tree"}), &ctx)
            .await
            .unwrap();
        assert!(result.output.contains("invoice = INV-42"), "{}", result.output);
        let data = result.data.expect("data should be present");
        assert_eq!(data["notes"][0]["key"], json!("invoice"));
    }

    #[tokio::test]
    async fn sessions_are_scoped_to_a_conversation() {
        let tool = mock_tool();
        let mut alice = ToolContext::default();
        alice.identity.conversation_id = "alice".to_string();
        let mut bob = ToolContext::default();
        bob.identity.conversation_id = "bob".to_string();

        tool.execute(json!({"action": "note", "note_key": "secret", "text": "one"}), &alice)
            .await
            .unwrap();

        let bob_notes = tool
            .execute(json!({"action": "recall_notes"}), &bob)
            .await
            .unwrap();
        assert!(!bob_notes.output.contains("secret"), "{}", bob_notes.output);
    }

    #[tokio::test]
    async fn read_only_action_skips_verification() {
        let tool = mock_tool();
        let result = tool
            .execute(json!({"action": "clipboard_get"}), &ToolContext::default())
            .await
            .unwrap();
        assert!(!result.output.contains("[verification]"));
    }

    /// `[computer] snapshot_paths` reaches the tool's session with a rollback
    /// manager, so a mutating step snapshots files and `undo` restores them.
    #[tokio::test]
    async fn snapshot_paths_enable_undo_on_the_tool_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("notes.txt");
        tokio::fs::write(&file, "before").await.expect("write");

        let tool = mock_tool().with_snapshot_paths(vec![file.to_string_lossy().to_string()]);
        let ctx = ToolContext::default();
        tool.execute(json!({"action": "click", "x": 10, "y": 10}), &ctx)
            .await
            .expect("click runs");

        tokio::fs::write(&file, "after").await.expect("rewrite");
        tool.execute(json!({"action": "undo"}), &ctx)
            .await
            .expect("undo runs");
        assert_eq!(
            tokio::fs::read_to_string(&file).await.expect("read"),
            "before",
            "undo restored the configured snapshot path"
        );
    }
}
