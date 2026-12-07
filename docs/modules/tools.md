# Tools Module

Capabilities the AI assistant can use to interact with the world.

## Design

- **`Tool` trait** — `name()`, `description()`, `parameters_schema()`, `execute(args, context)`
- **`ToolRegistry`** — Registration, lookup, execution with caching, circuit breaker, and trust-level filtering
- **`ToolContext`** — Execution context grouped into `identity` (user/conversation/sender), `sandbox` (working dir, limits, workspace root, `agent_workspace`), and `model` (provider/model name, skill trust), plus optional `delegation` scope and `ask_queue` handles
- **`ApprovalQueue`** — Human-in-the-loop approval system with risk levels
- **Argument validation at entry** — every execution path validates a call's arguments against the tool's own `parameters_schema` before any policy or execution work (`src/tools/schema_check.rs`); the error names the property so the model can self-correct instead of burning a tool iteration on the tool body's own error. A schema using keywords outside the supported subset (`type`/`properties`/`required`/`enum`/`items`/`minimum`/`maximum`) is skipped — logged once per tool, never a rejection — so external MCP schemas pass through untouched
- **Registration collision semantics** — `register` (static, startup) warns and replaces on a duplicate name; `register_dynamic` (MCP, plugins, runtime) **refuses** a name a static tool already owns, keeping the built-in — execution already preferred static tools and the advertisement list would have carried both entries, so the incoming tool was dead on arrival while still confusing the model, and an external server must not shadow a built-in by naming collision. A dynamic-vs-dynamic collision **replaces** the earlier instance as it always has (a test swapping in a mock adapter, a reconnect pointing the name at a new client), now with a warning

### Built-in Tools

| Category | Tools |
|----------|-------|
| File | `file_read`, `file_write`, `file_edit`, `glob` |
| Shell | `shell` (with allowlist) |
| Web | `web_fetch`, `web_search` |
| Code | `execute_code` (sandboxed) |
| Memory | `memory_search`, `memory_get` |
| Session | `sessions_list`, `sessions_history`, `sessions_send`, `sessions_yield`, `session_status` |
| Agent | `delegate`, `agents_list` |
| Interaction | `ask_user` (human-in-the-loop clarification) |
| Report | `write_report` |
| Browser | `browser` |
| Image | `image_generate` |
| PDF | `pdf` |
| Process | `process` |
| Grep | `grep` |
| Patch | `apply_patch` |
| Time | `time` |
| Todo | `todo` |
| Cron | `cron` |
| TTS | `tts` |
| Gateway | `gateway` |
| ACP | `acp_session`, `acp_spawn` |
| MCP | `mcp_connection` (auto-discovers MCP server tools) |
| Canvas | `canvas` |
| SDK | `sdk` |
| Nodes | `nodes` |
| STT | `stt` |
| Command Detection | `command_detector` |

### Notable Tool Behaviors

- **`todo`** — Whole-snapshot semantics: the input `{"todos": [...]}` IS the complete new task list and each call atomically replaces the stored state (last write wins; no partial merge). State lives in a `TodoState` shared by the tool, the registry, and the agent engine, persists to `~/.syscity/todos/<conversation_id>.json`, and is cleared automatically when a new user turn begins so the UI never shows a stale checklist.
- **`file_write` / `file_edit`** — Guarded by a read-before-edit `WriteGuard`: modifying an existing file the model has not read in this conversation (or that changed on disk since the last read) is rejected with corrective feedback. Successful writes record the new version, so read → edit → edit flows work without re-reading.
- **`shell`** — Output truncation keeps the head and the tail (command errors usually sit at the end). Results carry a `signal` field when the process was terminated by a signal, and every Unix child is spawned as its own process-group leader so timeouts/cancellation kill the whole group, not just the direct child.
- **`web_search`** — Providers are tried in the order `[search] providers` names them, and the first non-empty answer wins. Supported: `duckduckgo` (HTML scraping; no key, but returns a block page from datacenter IPs), `tavily`, `deepseek`, `brave`, `serper`, `serpapi`, `exa`, `firecrawl`, `bocha`, plus the cloud and custom providers. Each provider's key is `[search.keys].<name>`, falling back to the legacy `[search] api_key`. **`deepseek` needs no separate key**: its Search API (`POST https://api.deepseek.com/v1/tools/search`) is authenticated by the same bearer token as DeepSeek's chat models, so the key from `[providers.deepseek]` is used when `[search.keys].deepseek` is absent (an explicit search key still wins). The eval registry additionally appends `deepseek` ahead of DuckDuckGo whenever the run is on DeepSeek, so a benchmark measures the agent rather than a search quota. `depth=advanced` asks the provider for page text (`tavily`: advanced + raw content; `deepseek`: `need_content`) to save a follow-up fetch; otherwise `deepseek` returns its `summary` (the long, model-facing field) rather than the short UI `snippet`.
- **`web_fetch`** — Selection failures carry stable machine-readable codes in `data.code`; redirects are followed manually (max 10 hops) with every hop re-validated against the SSRF navigation guard; non-2xx responses are returned as successful results (status + body) rather than tool errors.
- **`write_report`** — Reports land in the producing agent's own workspace at `<agent-workspace>/artifacts/` (falling back to the legacy global artifacts dir for custom workspace layouts) and return an owner-addressed URL for the frontend preview. The document is authored as markdown or HTML and previewed as written. `GET /api/v1/artifacts/...?to=pdf` renders the HTML to a PDF download. The render goes through a real browser — the gateway holds one `BrowserPool` for export, shared with the debugging bridge when that is enabled — because the document is arbitrary agent-authored HTML and a partial CSS engine would not fail, it would produce a plausible-looking PDF with a broken layout. Markdown has no HTML to render, so it gets no export URL. Without the `browser` feature the export answers 501; with the feature but no pool yet, 503.
- **`ask_user`** — Pauses the turn on an `AskQueue` oneshot until the human answers via the web modal (`ask.required` / `ask.respond` over WS). Background contexts (delegated sub-agents, goal runner, cron/heartbeat/standing orders) refuse with a clear message instead of blocking.
- **Screenshot producers** (`browser`, `computer`, `screen_state`) — Large image payloads are written once to the content-addressed attachment store at `~/.syscity/attachments/sha256/<2>/<rest>`; tool results carry a compact `{"type":"image_ref",...}` marker plus a human note instead of megabytes of base64. Current-turn refs are materialized back as image blocks at request time; older-turn refs degrade to a one-line placeholder. Unreferenced objects are swept by `syscity observe prune`.
- **Output spill** — Successful tool outputs above 32 KiB (configurable, `ToolRegistry::with_spill_threshold`) are written to `<workspace>/.syscity/spill/` and replaced with a head/tail preview plus a retrieval hint. The exemption is path-aware: only calls whose path-like argument resolves under the spill directory return full content, which breaks the read → spill → read loop without exempting every `file_read`.

- **`delegate`** — A child runs as the agent the delegation is made *for*. `target_agent` arrives in the model's own arguments, so it is default-deny: any other name is refused, logged, and ignored, and the delegation task row records the agent that actually ran rather than the string that was asked for. Cross-agent delegation would need an operator-configured allowlist; see [delegation-wake.md](../delegation-wake.md) §3.5.
- **MCP tools** — Registered as `mcp__{server}__{tool}` and reached through the registry from both the agent path and `mcp.call_tool`, so blocked/degraded prefixes, policy hooks, approval and the content filter apply to either. A name the registry cannot dispatch (server not connected, or beyond `max_tools`) falls back to a direct client call, guarded by the blocked list alone; see [mcp.md](mcp.md).

### Security Features

- **Argument schema validation** — calls are checked against the tool's declared schema before execution (see Design); there is deliberately no generic "command injection character" scanner — the shell tool's whole job is running `;`/`|`/`$`, so the real gates are the shell-safety classes below, the permissions chain-aware rules, and the kernel fence
- **Sandbox mode** — Resource limits via `setrlimit` (Unix): memory, CPU, FDs, processes
- **Kernel write fences** — `workspace_only` command tools (`shell`, `execute_code`, `process`) are fenced at the kernel level, not just path-checked: Seatbelt on macOS, Landlock on Linux, AppContainer + Job object on Windows. The fence carries four clauses: **protected paths** (`.git` and `.syscity` stay unwritable even inside a granted root — a `.git/hooks` payload runs on the next `git` command, which is the escape the carve-out closes; Seatbelt enforces this, Landlock grants are additive and cannot subtract, so Linux relies on the granted-root boundary alone), **`[security] fence_network`** (default off: `curl`/`git fetch` are ordinary work; when on, macOS adds `(deny network*)`, Linux a seccomp socket filter, and Windows simply withholds the AppContainer network capability SIDs; the Linux filter denies `socket(AF_INET|AF_INET6)` and leaves `AF_UNIX` alone, because a network posture is not a reason to break dbus/systemd/docker IPC), **`[security] fence_namespaces`** (Linux only, default `auto`: build a private filesystem view around the command — root re-bound and marked read-only recursively, `/tmp` covered with a fresh tmpfs so other sessions' leftovers are invisible both ways, working trees plus `/dev`/`/run`/`/proc` re-bound read-write on top so `2>/dev/null` and AF_UNIX IPC keep working; `auto` degrades with a `warn!` when unprivileged user namespaces are unavailable, `off` skips the view, `require` refuses to run the command; there is deliberately no PID namespace — `pre_exec` runs once between fork and exec and cannot place the command itself into one), and the **seccomp escape-vector deny list** (Linux, on every fenced run regardless of posture: `ptrace`, `process_vm_*`, `bpf`, `keyctl`, module/mount/namespace syscalls and friends return EACCES — deliberately not EPERM, so the escalation classifier stays out of it; `clone3` gets ENOSYS so libc falls back to a filterable `clone`, and a `clone` carrying any `CLONE_NEW*` flag is refused). The three Linux layers each explain their own refusal: the view says "read-only file system" (EROFS — classified as a fence denial, offering the operator an approved unfenced re-run), Landlock says "Permission denied" (EACCES, deliberately unclassified), and the seccomp deny list is silent the same way — escape vectors never get an "do you want to leave the fence?" prompt.
- **Remote backends, and what they do with the fence** (`src/tools/process_runner/remote.rs`) — a `ProcessRequest` may name where it should run (`ExecutionBackend`, default `Local`, so nothing that does not ask changes). Selection is per request rather than a property of the process: `process_runner()` still builds and caches the platform runner, but `runner_for(req)` resolves a named backend instead, and it is the request — not the platform — that decides. Two backends answer the fence question differently, and the difference is the whole design:
  - **Docker translates it.** The granted roots become read-write bind mounts, `deny_network` becomes `--network none`, and the carve-outs become read-only mounts emitted *after* the roots that contain them, because a nested mount is what shadows an outer one. The host filesystem outside those mounts is not read-only but **absent**, which is a stronger statement than the local fence can make. One case needs more than a bind mount: docker will not bind a source that does not exist, and a `.git` that does not exist yet is exactly the path the agent must not be able to create — so an absent carve-out is shadowed with an empty read-only tmpfs instead. Note this is *better* than Linux's local posture, where Landlock cannot subtract a subtree and `.git` is protected by the granted-root boundary alone.
  - **SSH refuses it.** There is no far-side kernel a fence could be applied to, so a request carrying one is rejected with the reason and told to run locally or on docker. It is never run unfenced: quietly dropping the fence would turn the one guarantee this project is built around into a suggestion. An unfenced request runs, with every argument quoted — the command is reassembled into one string and parsed again by the remote shell, so an argument containing a space, a quote or a semicolon would otherwise become several arguments, or a second command.
  - **A backend is selected by name, from `shell`, `process` and `code_exec`.** The deployment declares them under `[security.execution_backends.<name>]` (`type = "docker"` with an `image`, or `type = "ssh"` with a `host`), and the agent asks for one by name — never by image or host — so what is reachable is the deployment's decision and the call only chooses among those. The name travels to the tool through the same per-call context the fence posture does. A name that is not configured is an **error rather than a quiet fallback to local**: a command that meant to run elsewhere and ran here instead would have answered a different question, and the error names what is available so the next call can be right. All three carry the same argument and the same rule, so they cannot disagree about what a missing backend means.

  - **What a broken backend says.** A missing client program is reported as the *backend* being unusable — "the `docker` backend cannot run: the `docker` command was not found — is it installed and on PATH?" — rather than the local runner's bare `failed to spawn 'docker'`, which names a program the caller never asked for. A permission error keeps its own meaning; only "not found" is relabelled. And a container is refused a working directory the fence did not grant, because a container sees only what was mounted: docker would otherwise answer "no such file or directory", which reads like a typo rather than a fence that never covered the path. The `ssh` options come from one builder shared with `computer::remote_control`, pinned by a test, so the two cannot drift into connecting differently.
  - **What a remote backend cannot do**, stated rather than discovered: the seccomp escape-vector deny list, `pre_exec` rlimits (an opaque closure, so there is nothing a container flag could be built from — docker's `--ulimit`/`--memory` would need the limits as *data*; they are dropped with a `warn!` rather than refused, because the shell tool sets one unconditionally and refusing would make the backend unusable), process-group kill at timeout, and the escalation path keyed on the local fence's stderr. All four are properties of the local runners, and a remote run is a weaker promise than a local one even when the fence survives the trip.
- **Workspace boundary** — `workspace_only` mode restricts file ops to `workspace_root`
- **Read-before-edit guard** — `file_write` / `file_edit` reject blind or stale writes to existing files (see `src/tools/write_guard.rs`)
- **Hooks** — Programmable gates before and after tool execution: pre-execute policy hooks can deny or route to approval; post-execute hooks can replace the output or block the result with feedback the model sees as an error. A Claude-Code-compatible shell hooks bridge (`~/.syscity/hooks.json`, fail-open) maps PreToolUse / PostToolUse / UserPromptSubmit / Stop events onto these points. Two built-in policy hooks sit behind the same slot, both **off by default** (`[security] shell_safety`, `[security] sandbox_interceptor`): shell-safety classifies each segment of a shell command — safe runs without prompting, risky asks, dangerous patterns are refused — and its content classes run **before** the safe-list early return, because the first token cannot vouch for the rest: a decoded payload piped into any shell (`base64 -d … | sh`, `bash <(base64 -d …)`, `sh -c "$(base64 -d …)"`, `eval "$(…)"`, including the `xxd -r`/`openssl enc -d`/`tr` spellings) is refused outright; reverse-shell shapes (`/dev/tcp/`, `nc -e`/`-c`, `bash -i >&`) are refused; any pipe into a shell interpreter (`cat script.sh | bash`) and ANSI-C hex-escaped strings (`$'\x2d..') ask; `socat` asks — and the interceptor applies a command/path blocklist plus a credential-shaped-argument check. They are composed *after* the shell hooks bridge, so an operator's `PreToolUse` deny can never be masked by a built-in ask
- **Approval queue** — Human-in-the-loop for high-risk tools with `RiskLevel` classification. The announcement is scoped to the conversation that raised it (`PendingApproval.session_id` → `approval.required` routes to that session's subscribers; no conversation means broadcast). This scopes the *prompt*, not the *decision*: any client holding the `write` scope can still answer any pending approval — the premise is a single operator, and owner-checked decisions are deferred until a second identity can connect (see tui.md).
- **Permissions** — Claude-Code-style gating in front of every tool call (`src/tools/permissions.rs`, evaluated in `ToolRegistry`'s gate before hooks, locked order: deny rules → hooks → ask rules → allow rules → mode → `requires_approval` fallback). A policy hook that matched the call and allowed it (`AllowByHook`) is authoritative and skips the fallback; a hook configured for other tools does not. The fallback asks a present human and **fails closed** (deny, naming the `allow` rule as the pre-approval path) in unattended contexts — cron, heartbeat, standing orders, goal runs, delegated sub-agents — where nobody can answer. A `[permissions]` config block holds the gateway-wide default mode (`default` / `accept_edits` / `plan` / `bypass`), an `allow_bypass` flag (bypass is refused without it), and `allow`/`deny`/`ask` rules — each `"tool"` or `"tool:glob"` matched against the call's primary argument (shell→command, file tools→path, web_fetch→url) — and, for tools with no primary argument (MCP tools among them), a bare rule with a `*` globs the tool **name** itself (`ask = ["mcp__gmail__send*"]`). For the command tools (`shell`/`process`/`execute_code`) matching is **chain-aware** (`src/tools/command_chain.rs` splits on `;`/`&&`/`||`/`|`/newline outside quotes): deny and ask fire when **any** chain segment matches, allow requires **every** segment to be covered — a benign prefix cannot launder a bad command past an operator, and a ride-along command cannot inherit the first one's approval. Caveats: `sh -c 'inner'` is one segment (prefix rules trust the program), and `$()`/backticks are inert text. Approve-and-remember writes one rule per chain segment; a remembered compound rule from an older release no longer auto-allows — the call falls back to ask, and one re-approval restores it durably. A session can override its mode (`sessions.set_mode`, ephemeral until restart; the TUI's `/mode` and the web composer's mode picker both do this — the picker reads the effective mode back from `sessions.get_mode`, which also answers for a conversation the store has not seen yet, unlike `sessions.list`'s `permission_mode`, and reports `allow_bypass` so the picker can grey out a mode the gateway would refuse) and the status line shows a `⨿ plan`-style tag while a non-default mode is active. Approvals offer three answers: approve, approve-and-remember (per-segment rules, or the parent directory for file tools), deny; dismissing the dialog is not one of them — the request stays pending until it is answered or times out, and aborting the turn denies the approvals it was waiting on (`ApprovalQueue::cancel_for_session`).
- **Call-level escalation** — a command tool call may carry a reserved `permissions` block (`{"require_escalated": true, "justification": "…"}`); the registry's gate turns it into an approval request before the tool runs, and a fence refusal at runtime can ask the same question after the fact (`src/tools/escalation.rs`). Approving re-runs the command **without the kernel fence**, and the result says so (`escalated: true`, plus a leading note the model reads). Only fenced runs escalate, only contexts with a human (`can_ask_a_human`) are ever prompted — cron, goals and delegated children keep the refusal silently — and `process`, which spawns a long-running child, takes only the declared form: its output arrives after the point where a refusal could be classified. Bypass mode does not suppress the prompt — bypass is a permission posture, and the fence is orthogonal to it; a `deny` rule still blocks the call before anything reaches the fence.
- **Read-only classification** — `ToolCapabilities.read_only` marks the ~20 observing tools; plan mode hides and refuses everything else. MCP/dynamic tools default to `read_only: false` and are therefore excluded from plan mode until classified.
- **Circuit breaker** — Tools disabled after 3 consecutive failures
- **Privilege filtering** — Privileged tools hidden when `skill_trust == Community`
- **Content filtering** — Secret scanning and PII detection in tool outputs via `ContentFilter`
- **Retry declaration** — `ToolCapabilities` carries `idempotent` and `compensation`, because a tool call whose outcome is unknown (a timeout) is exactly when a caller decides whether to try again, and only the tool knows. The default is the careful one — *not* idempotent, no compensation — so a tool that says nothing is never assumed safe to repeat; reads (`file_read`, `grep`, …) declare `idempotent: true`, the file writers name the undo they support ("write the content you read back"), and the one-way ones (`shell`, `send_message`, `delegate`, `mcp__*`) say so explicitly. `ToolRegistry::uncertainty_note` quotes the declaration on the timeout path. There is no rollback machinery for side effects, and the declaration exists so nothing pretends there is.

### MCP Integration

`mcp.rs` supports Model Context Protocol servers:
- Auto-discover tools from MCP servers
- Dynamic tool registration via `register_dynamic()`
- Prefix-based cleanup when servers disconnect (`deregister_prefix()`)

### Tool-surface budget (indexed degradation)

Every tool the model can see costs prompt space on every request: `get_definitions()` serialises each tool's name, description and `parameters_schema` into the request (`src/tools/types.rs`, `FunctionDefinition`). The surface is bounded — ~41 built-ins plus the gateway's dynamic set — but MCP servers and plugins attach to the same context share, and a deployment that connects several large servers can push the combined manifest into thousands of tokens of per-request overhead.

**Threshold:** when the total serialised tool-manifest size for a request exceeds **32 KiB or 10% of the target model's context window, whichever is smaller**, the request degrades to an indexed surface (`src/tools/tool_search.rs`). `Agent::preferred_tool_definitions` measures the manifest it was about to advertise (`ToolRegistry::manifest_size_bytes`) and, over the line, advertises three bridge tools instead of the manifest:

- `tool_search {query, limit?}` — rank the catalogue (`ToolRegistry::search_catalogue`) by name/description and return names with one-line summaries. Never the schema — the whole point is that the manifest left the context.
- `tool_describe {name}` — return one tool's full schema (`ToolRegistry::describe_for`). Visibility is re-checked, so it cannot leak a schema the advertisement withheld.
- `tool_call {name, arguments}` — run a named tool through `ToolRegistry::execute`, i.e. the ordinary gate: allowlist, permission engine, approval, sandbox fence, hooks and audit all apply. The indexed surface changes *visibility*, never permission.

This mirrors `Output spill` above: payloads leave the context, a retrieval hint stays. Under the threshold — every ordinary deployment — nothing degrades and the flat manifest is sent exactly as before. `docs/modules/tools.md`'s old "future work" note is now the implementation; the core set is not special-cased because `tool_search` reaches every visible tool by name.


## Key Types

```rust
pub struct ToolContext {
    /// Identity fields (who is calling the tool)
    pub identity: ToolIdentity,
    /// Sandbox / execution environment
    pub sandbox: ToolSandbox,
    /// Model / policy metadata
    pub model: ToolModel,
    /// Active delegation scope for delegated child agents
    pub delegation: Option<DelegationScope>,
    /// Ask queue for the `ask_user` clarification tool (None in
    /// non-interactive contexts)
    pub ask_queue: Option<Arc<AskQueue>>,
}

pub struct ToolIdentity {
    pub user_id: String,
    pub conversation_id: String,
    pub sender_id: Option<String>,
}

pub struct ToolSandbox {
    pub working_directory: PathBuf,
    pub environment: HashMap<String, String>,
    pub timeout: Duration,
    pub allowed_paths: Vec<PathBuf>,
    pub allowed_commands: Vec<String>,
    pub sandboxed: bool,
    pub memory_limit: Option<usize>,
    pub cpu_limit: Option<u64>,
    pub fd_limit: Option<u64>,
    pub process_limit: Option<u64>,
    /// Workspace boundary. `None` means the process-default workspace dir,
    /// resolved on first read.
    pub(crate) workspace_root: Option<PathBuf>,
    /// Owning agent's own workspace (differs from `workspace_root` for
    /// delegated children; where reports/artifacts are written)
    pub agent_workspace: Option<PathBuf>,
    pub workspace_only: bool,
    /// The kernel fence around command tools also denies outbound network.
    pub fence_network: bool,
    /// The Linux runner builds a private filesystem view around fenced
    /// commands (read-only root, private `/tmp`). Ignored elsewhere.
    pub fence_namespaces: NamespacePosture,
    pub plugin_allowlist: Option<Vec<String>>,
}

pub struct ToolModel {
    pub model_name: Option<String>,
    pub provider_name: Option<String>,
    pub skill_trust: SkillTrust,
}
```

```rust
pub enum SkillTrust {
    Community = 0,
    Trusted = 1,
}
```

```rust
pub enum RiskLevel {
    None,
    Low,
    Medium,
    High,
    Critical,
}
```

## Implemented Features

- Unified `Tool` trait with async execution
- Tool registry with registration, lookup, and execution
- Execution context with sandboxing and resource limits
- Path traversal and command injection detection
- Workspace boundary enforcement
- Approval queue with risk-level-based filtering
- Circuit breaker for failing tools
- Skill trust-based privilege filtering
- MCP client integration with auto-discovery
- Dynamic tool registration and deregistration
- Content filtering with secret scanning and PII detection
- Command detection layer for parsing structured commands from messages
- Streaming tool execution with chunk-based output
- Model and provider-based tool gating
- Sender-based tool access control
- Pre/post-execution hook points with deny, approval-routing, output replacement, and block-with-feedback
- Claude-Code-compatible shell hooks bridge for external gating scripts
- Kernel-enforced write fences for workspace-only command tools (Seatbelt / Landlock / AppContainer)
- Read-before-edit write guard for file-mutating tools
- Output spill of oversized results to workspace files with tail-preserving previews
- Content-addressed attachment store for tool-produced images
- Human-in-the-loop clarification via the `ask_user` tool

