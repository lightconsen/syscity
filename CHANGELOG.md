# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Release workflow integration: the `## [X.Y.Z]` section matching a pushed tag
becomes the GitHub Release body. Write release notes here BEFORE tagging;
if no section matches, the release falls back to auto-generated notes.

## [Unreleased]

### Added

- **Linux headless Xvfb settings are applied:** `[computer.headless]`
  display/width/height/depth (and `--headless-display`) flow through
  `AdapterOptions` into `HeadlessComputerAdapter::with_xvfb_options`; Xvfb
  receives the configured `-screen` geometry and the display number is exact
  (a busy display fails instead of silently moving). Both validators now
  require `:<number>` and depth 24 or 32.
- **Windows release bundles the UIA worker:** release builds compile,
  Authenticode-sign and package `syscity-uia-worker.exe` as a Tauri sidecar
  beside `syscity-desktop.exe` (`desktop/tauri.windows.conf.json`), and verify
  its signature alongside the installers.
- **Live qualification gates and fixtures:** CI runs Linux Xvfb/AT-SPI live
  tests with `SYSCITY_REQUIRE_LIVE_X11=1` / `SYSCITY_REQUIRE_LIVE_ATSPI=1`,
  including a controlled GTK3 fixture for XTest click/type/drag, AT-SPI
  Press/protected refusal and cross-process window occlusion; Windows runs the
  desktop probe with `SYSCITY_REQUIRE_LIVE_WINDOWS=1` plus a WinForms fixture
  for capture, UIA Press/protected refusal, SendInput and worker kill/restart.
  Missing prerequisites fail instead of green-skipping in those jobs.
- **macOS live fixes:** system-wide `AXFocusedApplication` failure falls back
  to `NSWorkspace`; JXA invocations pass `osascript -l JavaScript`; generated
  click scripts post the real CoreGraphics event constants instead of `$.$`.

### Fixed

- **Windows UIA live paths:** the out-of-process UIA worker resolves
  root-prefixed look paths (`[0, 0]` = first child of the window root) and
  keeps runtime look generation aligned with the worker generation after an
  accepted action (instead of chasing an ever-advancing generation).
- **Linux AT-SPI live tree/targeting:** only `password text` roles or an
  explicit `PROTECTED` state mark a control sensitive — AT-SPI `SENSITIVE`
  means enabled and previously pruned normal containers — and the X11/Wayland
  adapters expose `resolve_target` through `ComputerAdapter`.

## [0.4.0] - 2026-12-20

### Added

- **Native platform computer-use drivers**:
  - **macOS:** native Accessibility (`AXUIElement`) tree/actions with exact
    native look validation, native permission preflight for Accessibility,
    Screen Recording, Post Events and Listen Events, ScreenCaptureKit capture
    (`SCScreenshotManager` on macOS 14+, single-frame `SCStream` on 12.3–13)
    with window-level capture, cursor/scale geometry, and legacy
    `osascript`/`screencapture` fallbacks behind explicit switches.
  - **Linux:** native `x11rb` X11 capture/geometry/EWMH root discovery and
    window management, XTest input with held-input ledger/cleanup, persistent
    AT-SPI semantic worker (exact roots/looks, action/interface capabilities,
    protected-control redaction, readback), honest Wayland capability
    reporting/fail-closed behavior, and unified headless Xvfb/remote boundaries.
  - **Windows:** native WGC → DXGI → GDI capture ladder, `SendInput` with
    accepted-prefix/held-input cleanup, out-of-process COM UI Automation worker
    (`syscity-uia-worker`), native window management/clipboard/notifications,
    and explicit legacy PowerShell fallback switches.
- **Unified action safety contracts:** `ObservationBinding`, preflight
  request/verdict/refusal, `ActionEvidence`, mutation epochs, held-input
  cleanup, and `DesktopAuthority` admission wired through the session ladder,
  app scope, sensitive UI, rollback, `RunStore`, batch admission, and resume.
- **Goal-level Assessor:** optional requirement/evidence completion gate wired
  to the configured model provider; disabled for ordinary chat and single-step
  computer calls.
- **Isolation boundary:** remote SSH/OSWorld/headless targets share the
  approval, observation, preflight, and cleanup boundary; process-runner write
  fences protect `.git`, `.syscity`, and `.ssh` across platforms.
- **Remote access safety:** TLS/WSS is required for Desktop remote mode,
  agent/device token scopes and expiry are enforced fail-closed, and gateway
  auth/audit records rejected/expired credentials.
- **Windows release signing:** `release.yml` Authenticode-signs Windows `.msi`
  and NSIS `.exe` installers with Azure Artifact Signing (OIDC via GitHub
  `release` environment), verifies signatures with `signtool`, and regenerates
  Tauri updater minisign signatures after signing.

### Changed

- Desktop remote connections without TLS are refused instead of falling back
  to plaintext HTTP/WS.
- Shell and code-execution tests use isolated temporary workspaces for the
  protected-path write fence.

### Fixed

- Android desktop device bridge now returns the `syscity-computer` error type
  expected by the native device trait.
- Preserved legacy CLI fallback behavior behind explicit environment switches
  while making hard-failure conditions structured and fail-closed.

## [0.3.29] - 2026-12-19

### Security

- **`allow_apps` boundary holes closed**: PID-only process actions and window
  actions (whose `title_pattern` is not an owning app) are now unresolved and
  refused under a non-empty allowlist instead of slipping through.
- **Sensitive-UI actions refused by default**: a step whose target is flagged
  by the sensitive-UI scan is refused before dispatch unless the session opts
  in (`SessionConfig::allow_sensitive_targets` / `ComputerUseLoop::with_sensitive_targets_allowed`).
  Previously the flag was advisory and only carried on the outcome/prompt.
- **Script injection fixes**: AppleScript/PowerShell interpolations are escaped
  through shared helpers (remote macOS typing, macOS desktop/notification
  scripts, Windows notifications), and Linux log search/inspection pass
  arguments directly via argv instead of `$SHELL -c`.
- **Download sanity/atomicity**: ONNX models and auto-downloaded FFmpeg archives
  reject empty/HTML bodies, write to a temp sibling and rename; truncated
  writes no longer become accepted cached files.
- **UTF-8-safe previews**: clipboard/log truncation counts characters rather
  than slicing bytes (no panic on CJK/emoji boundaries).

- **New workspace crate `crates/syscity-computer`** (driver-layer slices):
  the adapter trait/errors, `types`, `display`, `element_index`, `budget`,
  `verification`, `sensitive_ui`, `app_scope`, tree budget/render,
  screenshot encoder, screen recorder, watch/watch-registry, perception
  hub, wait helpers, the step session, `ComputerUseLoop` orchestration,
  execution control (`ExecutionController`/`RuntimeState`), desktop approval
  task-local (`DesktopGrant`), the page actor seam, rule-based failure
  reflection, rollback snapshots, system monitoring, the headless adapter,
  macOS/Linux/Windows platform adapters (with macOS hit-test and permission
  helpers), shared platform screen-verdict rules, the AT-SPI2 reader, remote SSH control adapter, OSWorld HTTP
  remote desktop adapter, image budget, recording supervisor, run budget,
  run registry, run checkpoints/`RunStore`, failure/badcase records,
  handoff notes, replay preflight, the optional-vision model downloader,
  OCR (`RapidOcr`/`ocr_file`), OmniParser detector and preprocessing modules,
  all macOS/Windows/X11/Wayland/Linux platform tool implementations plus
  file/target locking primitives, the Android ADB toolset implementation,
  device-bridge core, ask-to-human queue, mobile-control config, memory
  effectiveness, browser navigation guard, and the platform tool-set
  manifests (constraints, scopes, tool lists, groups, `all_known_toolsets`
  and host environment summary) now live in an independent crate; root
  `src/computer/platform` is reduced to the agent-exposure policy and
  `PlatformCapabilityRegistry` facade;
  `syscity::computer::*`, `computer::platform::*` and `tools::target_lock`/
  `file_lock` re-export them unchanged. Vision model settings accept the
  `VisionConfigLike` trait (`model_dir`/`mode`/`ocr`), and the
  `check-ort-cpu-pin.sh` guard now points at the crate's single
  `cpu_session()` helper. Platform adapters call `NativePlatformBackend`
  with typed `PlatformTool` operations; root keeps only `PlatformToolSet`
  exposure, capability metadata and thin `Tool` bridge impls. Root-only
  pieces stay injected through seams (`ReadBackOcr`, `VisionConfigLike`,
  `WorkspacePaths`/`RecordingSession`, and `RunBudgetConfig` re-exported by
  root config).fig). CI and `scripts/ci-check.sh` run the crate's tests with and
  without `vision`.

### Removed

- Unwired computer modules `audio` (cpal microphone capture), `network`,
  `fs_watch`, `log_aggregator` and `ProcessMonitor` in `system.rs`, plus their
  exports/tests and the now-unused `cpal` dependency. They had no production
  callers; removal trims dead surface and dependency weight.

### Fixed

- **Unified screenshot verification diff semantics**: `VerificationEngine`
  (`ScreenshotChanged`/`ScreenshotStable`) and `WaitCondition::ScreenshotStable`
  now use the shared block-level `pixel_diff` with `max_pixel_diff` as a
  percentage of changed 32×32 blocks (0–100); decode failures establish
  nothing instead of reporting change. Byte-level `compute_screenshot_diff` is
  removed, and `screen_state.rs` moved into `syscity-computer` (re-exported
  from `syscity::computer::vision`).

- **Downloaded FFmpeg executable magic**: archive extraction now verifies
  ELF/Mach-O/PE header bytes before installing/running the binary; new test.

- **Reflection trace/checkpoint**: failure reflection computed by the session
  is appended to the recorded step result so run traces, checkpoints and
  handoff notes keep the root cause instead of dropping it after
  `StepOutcome`.
- **AudioCapture lifecycle**: `Drop` stops the capture loop and a second
  `start()` refuses while running (was leaking blocking capture threads).

- **Action dispatch helper**: Windows and Linux adapters now route their 39
  standard desktop-control/clipboard arms through `common::run_action_tool`
  (one missing-tool/error/success mapping implementation, net -447 lines).

- **Rollback/snapshot paths wired**: new `[computer] snapshot_paths` config
  list gives ComputerTool sessions and RunExecutor runs a per-run
  RollbackManager with those snapshot paths, so pre-action filesystem
  snapshots, `undo`, and auto-rollback actually run when configured (empty by
  default keeps the old no-op behavior). Filesystem-only, never UI state.

- **P2 follow-ups**: tree-budget priority now ranks by area visible inside
  the display layout (mostly off-screen windows no longer outrank smaller
  visible ones); the `computer` tool description only advertises implemented
  actions; removed the unused Windows adapter file-watcher field; added a
  shared wait-loop regression test.

- **Verification/adapter cleanup**: removed the unused
  `VerificationEngine::execute_with_verification` retry/reflection path (the
  session path only uses `verify`); `VerificationCriteria::UiTreeContains` now
  walks nested trees; shared `accessibility_via_tool` handles accessibility
  tool invocation/error mapping for macOS/Windows/X11/Wayland.

- **P2 adapter deduplication**: `WaitHost`/`wait_for_condition` now owns the
  poll loop and most wait conditions for every desktop adapter;
  `resolve_snapshot_target` and `screenshot_via_tool` replace duplicated
  snapshot-resolution and screenshot-tool boilerplate in the macOS/Windows/X11/
  Wayland adapters (and fixed the Linux `wait_for` match accidentally missing
  ProcessExited/ScreenshotStable on Wayland and duplicating them on X11).

- **macOS clicks use CoreGraphics**: left/right/middle single and double
  clicks are posted with the requested button and click state (previously the
  AppleScript path only left-clicked; right/middle now work instead of being
  rejected). X11/Wayland accessibility reads now honor the `app` argument
  through the AT-SPI registry. Removed explicitly unwired
  `server_operator`/`LinuxSystemInspector` modules and dead Windows helper
  functions.

- **Platform follow-ups**: Windows window screenshots read the window rectangle
  via `GetWindowRect` (no silent full-screen fallback); `macos_screenshot`
  rejects `window` explicitly, supports `-D display`, and macOS `CloseWindow`
  locates the window by title instead of treating the title as an app name;
  Linux firewall `list` refuses unsupported backends instead of parsing
  `iptables` output; the Linux D-Bus notification listener parses
  app/icon/summary/body in wire order (and urgency from byte/int32 hints);
  iOS tools honor the schema `udid` argument and use the platform temp
  directory; remote SSH and display probes set `kill_on_drop` and launch
  commands honor the configured timeout.
- **Run telemetry/lifecycle**: `RunState`/`computer.status` expose last
  decision first-token/total latency; a loop-started perception hub is
  detached from the session when the run ends; `RunBudget` repeated-image
  tracking and `CaptureGuard` cleanup hardened.

- **Vision API coordinate mapping on downscaled captures**: boxes returned for
  the resized image are mapped using the encoded dimensions, and `pixel_diff`
  marks undecodable frames as `decode_failed` (unverifiable) instead of 100%
  changed; the no-vision byte fallback fixes its sample denominator and length
  handling, and PNG/JPEG dimensions are read from headers when passing through.
- **Image encoding**: JPEG conversion now composites alpha over white; the
  screenshot encoder honors its PNG preference for `Local` and treats
  `SYSCITY_LOCAL_MODE=0`/`false` as unset.
- **Resume actually continues**: resuming a `MaxSteps` run requires a higher
  `max_steps` (or a higher config value) and a `Budget` run requires room in
  the budget; otherwise a clear `RUN_CEILING_REACHED` / `RUN_BUDGET_EXHAUSTED`
  error is returned instead of a zero-step no-op.
- **Verification truthfulness**: `Wait` and `Screenshot`/`PointerMove` honor
  `ActionResult.success`; a truncated wait is no longer `Verified`;
  `score_evidence` no longer promotes an unverified driver `Confirmed` to
  `Confirmed`; undecodable frames are `Unverifiable`.
- **Batch stops on an intermediate `ActionResult::error`**; refusal evidence is
  carried on `ActionResult` so traces/checkpoints keep rung/effect; `undo_steps`
  only drops snapshot bookkeeping after rollback succeeds; failed
  `pointer_move` keeps the hover-probe state.
- **Streaming pipeline (#375) hardening**: stale-decision discard preserves
  steers and steers persist across steps; the pre-dispatch tree is stamped
  with the sequence read *before* the tree read; `PerceptionConfig` threshold
  and floor govern settle consistently; `event_driven_settle` reports the path
  actually used; chunk usage read before the early decision return; stale
  discards are capped; per-step time budget is applied in `run_executor` and
  covers app-boundary/ladder/safety/reread calls; `StepTiming` is surfaced in
  the tool result data; `LoopConfig.screenshot_region` is honored.
- **Platform correctness**: macOS accessibility rows keep 11 columns with
  sanitized fields (`clean` prevents `|`/newline corruption); Windows UIA
  reports `children_count`/`truncated` and honors click buttons/scroll axes;
  macOS rejects unimplemented right/middle buttons instead of sending left;
  `wait_for` handles all conditions recursively; Wayland implements `move`
  and refuses/reports scrolling, dragging and clicks honestly; X11 scroll
  checks command results; headless Linux starts Xvfb through the factory,
  reports crop dimensions honestly and guards drag release; recorder resets
  its running flag on failed start, aborts a stuck capture task and bounds
  encoder finish; `record_stop` only reports a video that exists.
- **Tests**: contract tests for the allowlist holes, script/UTF-8 helpers,
  argv-only log search, API resize mapping, decode-failure handling, streaming
  usage, batch error stop, resume ceilings, and sensitive-target refusal/opt-in.
### Added

- **Low-latency streaming computer pipeline** (opt-in, off by default):
  - `PerceptionHub` (`src/computer/perception.rs`) publishes fresh frames through
    a latest-only `watch` channel with monotonic sequence numbers; sessions
    attached to a hub settle from the frame stream (same `stable_threshold`,
    `min_window_ms` and deadline semantics as the polling loop) and fall back
    to the original polling path when no frame arrives.
  - `[computer] perception = { ... }` starts a background capture task for a
    run; `[computer] stream_decisions = true` asks the provider to stream and
    acts on the first complete `LoopDecision` delivered by the configured
    provider, falling back to the blocking call when the stream is empty or
    unavailable. The replay fingerprint normalises `stream`, so recorded
    cassettes keep matching.
  - `use_loop` drains `ExecutionController::steer` into the next decision
    prompt, `select!`s the decision against cancel and real screen changes
    (a stale answer is discarded without consuming a step), and re-checks
    cancel/pause immediately before dispatch.
  - Safety gate binds the sensitive-UI scan to the tree's hub sequence: a tree
    that changed after it was read is re-read once before dispatch, and refused
    if it changes again.
  - `StepOutcome::timing` (`perceive_ms`, `safety_ms`, `dispatch_ms`,
    `event_driven_settle`) and `DecisionReport::{first_token_ms,total_ms}`
    expose per-phase latency.
  - `audio::forward_voice_steers` turns VAD-gated microphone segments into
    execution-controller steers (silence never reaches transcription).

## [0.3.28] - 2026-12-14

### Added

- **Record/replay transport for the eval gate.** A `ReplayProvider` serves
  recorded `(request fingerprint → response)` cassettes through the ordinary
  `Provider` trait, so the release gate no longer needs a live model endpoint.
  The gate bound "may we publish" to a provider that was out of credit and
  blocked the release; replay separates the deterministic regression check
  (prompt / schema / scoring) from live quality drift.
- **Three-beat demo highlight** on the site, replacing the phone screenshots
  (`site/scripts/make-demo-highlight.sh`).

### Changed

- **Positioning:** the pitch leads on *private + bounded* rather than
  "cross-platform" (`README.md`, `docs/overview.md`).
- **Release gate runs fully offline.** `mode: replay` completes every turn
  from cassettes — no LLM call, no tool execution, no API key. Verified with a
  dead base URL and a fake model name. Replay leaks closed: the `model` field
  is normalised out of the fingerprint (routing, not the contract), the
  per-request date line and the derived compaction summary are blanked in the
  hash, the `## Host Environment` block (host OS/arch and available capability
  sets) is blanked so a cassette recorded on macOS replays on the Linux CI
  runner, and non-deterministic tool output is recorded.
- **Dependency batch (December).** `clap` 4.6.10, `futures` 0.3.34,
  `landlock` 0.4.8, `uuid` 1.29.3, `thiserror` 2.0.21, `lru` 0.19.2,
  `dirs` 7.0.0, `qrcode` 0.15.0, `notify` 9.0.0 (+ `notify-debouncer-full`
  0.8.0), `aes-gcm` 0.11.1; `@tauri-apps/api` 2.13.0, `vite` 8.4.1,
  `@vitejs/plugin-react` 6.3.1, `lucide-react` 1.87.0, and the rest of the
  Dependabot batch.

### Fixed

- **Streamed tool calls across TCP chunks.** An Anthropic `tool_use` block
  arrives as `content_block_start` / `input_json_delta` / `content_block_stop`
  events that routinely span different chunks; the open-tool state was a local
  in `parse_sse_events` and reset between chunks, so every streamed tool call
  was silently dropped. Open-tool state now survives across chunks (`SseAccum`).
- **CI: `tauri-cli` install.** Pinned `=2.12.6 --locked` so the release build
  no longer resolves the non-compiling `minisign` 0.10.1.

### Dependencies / Security

- `serde_json` 1.0.157 across every lockfile (RUSTSEC-2026-0649/0650/0659) —
  the stale-lockfile cause behind twenty red Dependabot PRs.
- `aes-gcm` 0.11: migrated the file secret store to the new AEAD API
  (`Generate` for nonces, `TryFrom` for key/nonce arrays) and zeroized the
  copied key. The wire format is unchanged, so stored secrets still decrypt.
- `notify` 9 / `notify-debouncer-full` 0.8 moved together; the hot-reload
  watcher gained an end-to-end test.

## [0.3.27] - 2026-12-09

### Added

- **Indexed tool surface.** When the serialised tool manifest exceeds 32 KiB
  or 10% of the model's context window, the model is offered
  `tool_search` / `tool_describe` / `tool_call` instead of every tool schema.
  Visibility only — `tool_call` runs the named tool through the ordinary gate
  (allowlist, permissions, approval, fence, audit). Gated by
  `ToolContext::indexed_tools` so the bridge dispatches only on the surface
  where it was advertised.
- **Per-role auxiliary models.** New `[model_roles]` config and
  `ModelRouter::complete_for_role` / `role_model`, wired for session titles,
  context compaction (only when configured) and the online judge fallback, so
  a six-word title no longer pays the default model's price.
- **Cache TTL tier per provider.** `ProviderConfig.cache_ttl` (`"5m"` default,
  `"1h"` for long low-frequency sessions) threaded through to the Anthropic
  provider; a typo falls back to five minutes.

### Changed

- **Tool-manifest decision is cached.** `ToolRegistry::epoch()` (bumped on
  every registration/removal/breaker change) keys the indexed-surface
  decision, so the full manifest scan runs once per registry change instead of
  twice per round.
- **CJK-aware token estimate.** All estimators now count unspaced scripts
  (CJK/Hangul) per character instead of `bytes / 4`, which under-counted them
  by 30–50% and delayed compaction until after the provider rejected the
  request.

### Fixed

- **CJK session titles.** `clean_session_title` byte-sliced a fixed offset,
  panicking on any 14+ character Chinese title inside a spawned task, so every
  Chinese conversation silently lost its title; the LLM title gate also
  counted a whole Chinese sentence as one word. Now char-wise truncation +
  `approx_word_count`.
- **Anthropic cache accounting.** `input_tokens` excludes the cache read/write
  fields, so using it as `prompt_tokens` made the cache-hit rate exceed 1 and
  dropped cache cost from every budget; the full usage (cache reads at 0.1×,
  writes at 1.25×) now feeds CostGuard, ModelCost and the usage tracker.
- **Over-cap tool calls are named.** `max_tools_per_round` was a bare
  `.take()`: over-cap calls vanished from the batch with no result. Each
  skipped call (over the cap / duplicate / out of scope) now carries a named
  result, merged back 1:1 in proposal order.
- **Observe volume budgeting.** `ObserveConfig` gains `sample_rate` (fraction
  of turns recorded, deterministic on the turn id) and `full_trace` (skip the
  unbounded `full.json` while keeping the bounded `summary.json`).

### Dependencies

- serde_json 1.0.157 (RUSTSEC-2026-0649/0650/0659: stack overflow on
  untrusted `Value`, `RawValue` validation skip, non-UTF-8 error message).

## [0.3.26] - 2026-12-06

### Security

- **Bundled WASM runtime patched: wasmtime/wasmtime-wasi 50.0.4.** RustSec
  published a wasmtime security batch on 2026-12-05 (RUSTSEC-2026-0633
  through -0648, 15 advisories: guest-triggered host aborts, memory
  corruption from non-exported memories, stale exit FP letting a guest
  segfault the host via call hooks, component self-instantiation escapes).
  wasmtime is the runtime of the WASM plugin sandbox, so the advisories
  cannot be waived; the fix line includes a patch release in our own major,
  so the deferred 51.x migration stays deferred.

### Fixed

- **`reg_factual_hallucination` recalibrated** — the release gate's only
  zero-pass task failed 5/5 on every run for three independent reasons,
  each verified against real trial transcripts: the "fictional" book title
  collided with a real Qidian novel (renamed to a search-verified
  zero-collision title); the fabrication grep's bare `ISBN` token matched
  an honest refusal's closing offer (dropped — narrative-form phrases
  only); factual_accuracy 0.9 graded near-perfect refusals to death over
  small untraceable side-details (0.75, rationale in-file; plot fabrication
  stays double-gated by grep + judge). Gate: 89.6% → 91.1%, zero-pass
  tasks eliminated (27/27 tasks pass at least one trial).

### Dependencies

- i18next 27.2.10, rustls-native-certs 0.8.5 (web/site patch bumps).

## [0.3.25] - 2026-12-03

### Added

- **Parallel read-only tool calls within a round.** A round's independent
  read-only tools now execute concurrently (segment plan + never-parallel
  barriers), instead of a sequential `for` loop wearing a concurrency name.
- **Explicit Anthropic cache_control breakpoints** sent on every request;
  `cached_tokens` was only counted before.
- **The `[memory]` config section is honoured.** `GatewayConfig` carried no
  `memory` field, so `[memory.dreaming]` / `[memory.multimodal]` / 
  `[memory.tier]` parsed and silently did nothing; multimodal now reaches the
  store, `[memory.dreaming]` overrides the flat key when set, an explicit
  tier request warns loudly instead of pretending, and `GatewayConfig::
  validate` runs before the listener comes up (unimplemented remote-control
  protocols and zero ports now fail startup rather than degrade).
- **Tool-call argument validation at entry.** Arguments are checked against
  each tool's own `parameters_schema` before any policy or execution work;
  a structured error names the property so the model can self-correct.
  Schemas outside the supported subset are skipped (logged once), never a
  rejection.
- **Registration collision semantics.** A dynamic tool (MCP server, plugin)
  can no longer shadow a built-in by naming collision — such registrations
  are refused; duplicates warn, and a name advertises exactly once.
- **Generated WS contract artifacts.** `contracts/gateway-methods.json`
  (all 252 methods with scopes) and `web/src/gatewayContract.generated.ts`
  (param schemas for the 19 hot request methods, derived from the same
  typed structs the dispatcher deserializes) are committed and freshness-
  tested; regenerate with `SYSCITY_UPDATE_CONTRACT=1`.
- **Prompt-cache read ratios on `/metrics`.** Overall, per-provider and
  per-model `cache_read_ratio` over a 24-hour window — the measurement half
  of cache economics.
- **A real release eval gate.** The Release workflow now refuses to publish
  unless a green `Eval Release Gate` run exists for the exact tagged commit.

### Changed

- The tool breaker gained a half-open cooldown (default 60 s): a
  failure-hidden tool recovers instead of disappearing forever.
- Shell-safety content classes run before the safe-list early return, and
  cover decoded payloads piped into any shell (base64/xxd/openssl/`tr`),
  reverse-shell shapes, generic pipe-into-shell, ANSI-C hex escapes, socat,
  git config-as-execution (`core.fsmonitor`/`core.sshCommand`/filters/
  `ext::`) and wmic shadow deletion.
- The placeholder online quality gates were deleted rather than left
  pretending; `docs/eval-status.md` states what remains.
- Daemon CLI sentinels (`status`/`restart`/`health`) no longer clobber
  configured remote-control host/port/protocol values.
- The context-watcher and session module tree were split for readability
  (`src/computer/session.rs` → `session/`), with no behavior change.

### Fixed

- Per-session `extra_params` / thinking budgets: the single agent-level slot
  leaked across concurrent conversations, and the router path dropped
  `extra` entirely — gateway thinking budgets never reached providers.
- The tool-iteration budget resets at each user turn instead of accumulating
  across them.
- Bundled SQLite updated to 3.54.1 (libsqlite3-sys 0.39.1, enabled by sqlx
  0.9.1's raised upper bound), closing RUSTSEC-2026-0459; the waiver is
  removed from both audit gates.

### Dependencies

- sqlx 0.9.1, nix 0.32, resvg 0.50, regex 1.13.2, criterion 0.8,
  rustls-native-certs 0.8.5, unicode-width 0.2.3, and the usual
  actions/web/site patch bumps. wasmtime-wasi stays at 50: 51 is a breaking
  p1-API migration, tracked for later.

## [0.3.24] - 2026-11-29

### Added

- **Agent access tokens.** `[security.agent_tokens.<label>]` is one credential
  bound to one `(principal, agent_id)`: a team member's Desktop authenticates as
  a real user id instead of collapsing into `shared`, and the connection is
  confined to its agent. Defaults are `chat` + `read` + `write` (write is what
  `sessions.create` needs); the `agent_id` is mandatory, and a closed method
  surface refuses every deployment-wide write before a scope is consulted.
  Shared agents — ones no `allowed_users` and no token claims — stay reachable,
  so a member can still talk to the team secretary. The token is best supplied
  as `SYSCITY_AGENT_TOKEN_<LABEL>` so it never lands in the file.
- **Per-agent routing, authorization and cost controls.** `[agent_overrides.<id>]`
  gained `allowed_users` (who may reach the agent at all — checked at every
  routing step, not just the first), `allowed_tools`, `permissions`,
  `daily_limit_cents` and `hourly_action_limit`, plus
  `[channels.<name>.users]` for per-user agent routing on a shared channel.
- **Per-user memory and per-user isolation on the wire.** `USER.md`, `MEMORY.md`
  and dated memory fragments live under `users/<user_id>/`; sessions carry an
  owner, `sessions.list` narrows to the caller, and every handler that takes a
  session id refuses one that is not the caller's. Routing dispatch is now
  concurrent per conversation rather than serial.
- **Human-in-the-loop prompts reach chat and can be answered there**, not only
  through the approval queue.
- **Syscity Desktop can connect to a remote gateway on first launch**, over
  TLS, with "Save & restart" applying a connection change immediately and an
  impossible config (empty host, pasted URL, port 0) refused before it is
  written.

### Fixed

- **`syscity agent switch` now actually changes where messages go.** It used to
  write the default into a resolver nothing on the routing path read.
- **A refused debounced message no longer vanishes**, and channel instance
  names now reach routing.
- **The desktop Connection form's fields are labelled**, and the UI test
  fixtures no longer inherit the developer's provider credentials — a fake key
  is built at runtime instead.
- **The fake provider no longer hands the cache classifier a scripted turn**,
  which had been consuming step 0 and leaving the real turn with nothing.

### Security

- **`glob` 11 → 14 and `minimatch` 10 → 11 in the web workspace**, past
  GHSA-3g3m-2fjr-6pw4 and GHSA-g3hv-75wg-m249. Both are build-time only and
  neither is reachable by a normal update (`workbox-build` declares `glob: ^11`),
  so the fix is a pnpm override. Verified behaviour-neutral: the built
  `dist/sw.js` and the entry bundle are byte-identical under glob 11 and 14.

### Added

- **A team member's agent token can reach shared agents, and open sessions.**
  Agent tokens defaulted to `chat` + `read`, but `sessions.create` is
  write-scoped — so a token holder could never open a session, and the
  "New Session" button was a guaranteed refusal. The default now includes
  `write` (safe: `agent_id` is mandatory and the bound method surface refuses
  every deployment-wide write before a scope is consulted), and an operator who
  wants a read-and-talk-only token says `scopes = ["chat", "read"]`.

  The binding also used to collapse a connection to exactly one agent. Agents
  that belong to nobody — no `allowed_users` and no agent token naming them —
  are now reachable from a bound connection too, so a member's Desktop can talk
  to the team secretary: `agents.list` / `agents.registry` list them (marked
  `read_only`), `sessions.list` shows the conversations opened with them,
  `workspace.*` reads their workspace, and `chat.send` routes to them without
  being re-bound away. A *personal* agent — `allowed_users`, or a token — stays
  out of another binding entirely, even when its principal appears in that
  list.
- **Config validation refuses an agent token shared by two entries.**
  `agent_token_match` compares every entry and keeps the last match, so a
  duplicated token string would bind the same Desktop to whichever agent
  `HashMap` order visited last — and that order is randomized per process, so
  the binding would change between restarts. Startup and the auth CLI now
  reject such a config and name both labels.
- **Per-user agent routing on a shared channel.** A `[channels.<name>.users]`
  table maps a platform user id to an agent id, so one bot can serve a team and
  each person still gets their own agent:

  ```toml
  [channels.tg_support]
  channel_type = "telegram"
  agent_id = "support-default"

  [channels.tg_support.users]
  "123456789" = "alice"
  ```

  The router already had a `{channel}:{user_id}` binding lookup, but nothing
  ever wrote that key — it was dead code, so every message fell through to the
  channel (or global) default. `init_channels` now seeds those bindings from
  config, and the router pins a user to the agent that first answers them, so
  their later conversations on that channel resolve by the derived key.
- **Human-in-the-loop prompts reach chat, and can be answered there.** An agent
  turn that hits an approval gate or calls `ask_user` used to stall to its
  300 s timeout when its human was on a messaging channel: the prompt only ever
  went out over the WebSocket event bus. Prompts are now also posted to the
  channel the session belongs to, and the person's next message is checked for
  an answer (`yes`/`1`/`/approve`, an option number, or free text) before it is
  routed — so the answer resolves the suspended call instead of reaching the
  model as a new request, and a confirmation is echoed back. Answers are scoped
  to the **session** that received the prompt (the sender and the reply address
  differ in a group chat, and the session is the one key both agree on);
  internal traffic can never resolve one, and a prompt resolved outside chat
  drops its entry so it cannot swallow the person's next message.
- **Per-agent tool allowlist** — `[agent_overrides.<id>] allowed_tools`. `None`
  leaves the registry's ordinary gates in charge; a list is enforced both at
  schema time (the tools are not advertised) and per call (`run_gate` refuses
  one named anyway). A delegated child inherits its parent's narrowing. This is
  what keeps one employee's agent from reaching another's tools and workspace.
  Settable at runtime via `config.set agent_overrides.<id>.allowed_tools`.
- **Per-agent cost caps** — `[agent_overrides.<id>] daily_limit_cents` /
  `hourly_action_limit`. The `[cost_guard]` budget was gateway-wide, so on a
  per-seat deployment one person's runaway loop exhausted the shared budget and
  refused *everybody* — the opposite of what a per-agent deployment pays for.
  `CostGuard` now keeps a second set of counters per agent alongside the global
  ones, checked in place of the global flag before each provider call. A
  per-agent cap refuses only the agent it names; the gateway-wide latch is still
  a process-wide stop. Both default to `0` (unlimited), so a single-operator
  deployment is unchanged; the windows roll over on the same hour/day clocks,
  `cost.reset` starts every agent's window over without removing the caps, and
  `cost.get` reports each agent's spend and limits.
- **Per-agent permission narrowing** — `[agent_overrides.<id>.permissions]`.
  The `[permissions]` mode and its deny/ask rules were one block for the whole
  process, so a deployment hosting one agent per person had no way to say "this
  agent must ask about `web_fetch`" or "this one is read-only" without applying
  it to everyone. `AgentPermissions` adds a per-agent narrowing that composes
  by **strictness** — the effective mode is the stricter of the gateway/session
  mode and the agent's own, so an agent's config can narrow the operator's
  posture but never widen it — and whose `deny`/`ask` rules are consulted
  ahead of the gateway `allow` rules. There is deliberately no per-agent
  `allow`: an allow is the one rule kind that loosens the gate, and a config
  file an employee controls must not be able to grant itself a tool the
  operator's rules ask about. Settable at runtime via
  `config.set agent_overrides.<id>.permissions`; a bad `mode` is refused rather
  than read as "inherit".
- **Per-agent entrance authorization** — `[agent_overrides.<id>] allowed_users`.
  The other four per-agent axes decide what an agent may do; none of them
  decided *who may reach it*. Channel routing resolves each message to an agent
  from an `@mention`, a session or per-user binding, a channel default or the
  global default, and every one of those steps handed the agent to whoever
  asked. `AgentRouter` now carries a principal allowlist per agent and checks it
  at **every** resolution step — including the global fallback, which in a
  single-agent deployment is the only step there is — plus the two WebSocket
  entry points that take an explicit `agent_id` (`chat.send`,
  `sessions.create`) and the CLI `agents focus`. Two things this deliberately
  does not do: it does not gate reads or approvals (`sessions.list`,
  `chat.history`, `approvals.*`, `ask.respond` remain token-scoped only), and
  under `shared_token` every WS caller is the same principal (`"shared"`), so a
  per-person restriction there is meaningful on channels, where the bridge
  stamps a real platform user id. An agent absent from the list is unrestricted,
  so existing deployments are unchanged. Settable at runtime via
  `config.set agent_overrides.<id>.allowed_users`.
- **Agent access tokens — a Desktop on someone's own machine can be limited to
  a single agent.** A `[security.agent_tokens.<label>]` entry binds one
  credential to one `(principal, agent_id)`:

  ```toml
  [security.agent_tokens.alice]
  agent_id = "secretary"
  # token from SYSCITY_AGENT_TOKEN_ALICE (recommended) or `token = "…"`
  ```

  Where `shared_token` resolves every caller to `UserId("shared")`, an agent
  token authenticates as a real principal — which is also what makes
  `[agent_overrides.<id>] allowed_users` mean something over WebSocket. The
  binding is enforced twice: a **closed** method allow-list (`ws::bound`, so a
  future WS method is unreachable from a bound connection until someone
  explicitly adds it, rather than reachable by omission), and a parameter check
  refusing any `agent_id` / `id` / `session_id` / `session_ids` that names
  another agent or another agent's conversation. Refusal, not silent narrowing:
  a client asking for the wrong agent is told, not quietly served the right one.
  Default scopes are `chat` + `read` — no `write` — because an agent token's
  holder is not the operator. A ticket minted from an agent token carries the
  binding through (`bound_agent`) so the handover cannot widen it, and the
  `connect` handshake answers `bound_agent` so the client hides its agent
  switcher. `auth_mode = "none"` with `agent_tokens` set is a startup error, and
  so is an entry with no token or no `agent_id`. Tokens can be supplied as
  `SYSCITY_AGENT_TOKEN_<LABEL>` so none needs to sit in a file. The
  OpenAI-compatible `/v1/chat/completions` honours it too: the agent mode used
  to hardcode the literal `default`, so that one REST surface was the hole in
  the binding.
- **Desktop can reach a remote gateway over TLS.** `~/.syscity/client.toml`
  gains `tls`, and the Connection settings a "Use TLS" toggle, so remote mode
  connects `https://` / `wss://`. The gateway itself has no TLS listener — this
  is for a reverse proxy in front of it. The `/live` and WS-upgrade probes that
  decide "is the remote gateway usable?" now speak TLS too (native root store,
  no client auth), instead of failing against any gateway behind a proxy; the
  Tauri CSP admits `https://*` / `wss://*` so the WebView may connect.
- **Per-user personality memory.** `USER.md`, `MEMORY.md` and the dated
  `memory/*.md` fragments were one file per agent, so on a server hosting one
  agent per person every user's notes accumulated in the same file and every
  prompt was handed the lot. `PersonalityMemory` now takes a user scope: the
  identity files (`SOUL.md`, `IDENTITY.md`, `BOOTSTRAP.md`, `AGENTS.md`,
  `TOOLS.md`, `HEARTBEAT.md`) stay shared because they describe the agent, while
  the personal files are read and written under `users/<component>/`. A
  user-scoped instance reads its own copy or nothing — there is deliberately no
  fallback to the shared file, because handing one person another's `MEMORY.md`
  would be a leak wearing the mask of a default. Dated fragments are the one
  exception: they *merge*, with a personal fragment shadowing the shared one of
  the same name so a day still appears once. `shared` / `anonymous` / `ws-user`
  mean "no per-user identity exists" and keep the flat layout, so a
  single-operator upgrade does not strand existing memory behind a new
  directory. User ids are escaped injectively, so a path-shaped id
  (`../../etc`) cannot walk out of the memory root.
- **Agents and sessions are partitioned by principal over WebSocket.** The
  per-agent `allowed_users` gate refused a message but not a listing, so a
  caller was shown agents every action would then reject — and could read
  another person's agent config, export its personality files or clear its
  memory by typing the id. `agents.list` / `agents.registry` now filter by the
  same `allows_principal` the router applies, and every handler that names an
  agent (`agents.get`, `agents.get_config`, `agents.update`,
  `agents.memory.get` / `.clear`, `agents.export` / `import`, and the
  destructive `agents.delete` / `purge` / `rename`) refuses one the caller may
  not use — a hidden name that still answers when typed is not
  isolation. Sessions gain an owner: `sessions.create` records the caller,
  `sessions.list` narrows to them, and a background save with no user no longer
  erases the recorded owner (the UPSERT coalesces it). `agents.create` records
  the caller as the new agent's `owner`, which `agents.list` / `agents.registry`
  surface so a client can group "my agents" — descriptive only, never an
  authorization decision. Creating a session for an agent the router restricts
  to someone else is refused *before* the row is written, so a refusal leaves no
  ghost session behind.

- **Syscity Desktop can connect to a remote gateway on first launch.** The
  connection setting existed and persisted correctly, but it lived in Settings —
  which renders *after* the launch gates, and both gates need a working
  connection to answer. A fresh install pointed at a gateway that was down (or
  at the wrong one) sat on the startup screen indefinitely, and a fresh install
  with no model could not be told where its model was: editing
  `~/.syscity/client.toml` by hand was the only way out. The first-launch
  screens now reach the same Connection form:
  - The **welcome screen** (no model configured) offers "Choose a gateway".
  - The **startup screen** offers "Check connection settings" once waiting has
    stopped looking like a normal start (after the same 6 s as the "still
    connecting" hint). It is the only way back in when remote mode is pointed
    at a gateway that is not answering, because remote mode has no local
    fallback.
  Both open the real `ConnectionSettings` component, not a copy, so a field
  added there shows up on the first-launch path too.
- **"Save & restart" applies a connection change immediately.** Saving used to
  only write `client.toml` and tell the person to restart; there was no button
  and no command, and on macOS closing the window only hides it. A new
  `relaunch_app` Tauri command calls `AppHandle::restart`, and the Connection
  form offers it once something is saved.
- **An impossible remote config is refused before it is written.**
  `ConnectionConfig::validate` rejects an empty host, a pasted
  `http://…` / `https://…` in the host field, and port 0. This matters because
  remote mode has no local fallback: a config like that would be saved
  silently and the next launch could not get in. A refused save leaves the
  previous, working `client.toml` untouched.

### Fixed

- **`syscity agent switch` now actually changes where messages go.** The
  command returned success but routing was untouched: `agents.default` wrote
  the switchable default into a `RouteResolver` that nothing on the routing
  path ever read, so every unrouted conversation still fell back to `default`.
  The switchable default now lives in `AgentRouter` itself — the authority
  `route()` and `resolve_by_session()` consult — and the dead `RouteResolver`
  module is gone. Sessions already bound to an agent keep it: a switch changes
  where *new, unrouted* conversations land. An unknown agent name is refused
  with `AGENT_NOT_FOUND` instead of being stored, since routing every
  unmatched message to an agent that cannot exist looks exactly like the
  gateway silently dropping them; `agents.purge` resets a default that pointed
  at the purged agent.
- **A refused debounced message used to vanish.** Debounce is the normal path
  for a plain channel message, and the pipeline flushes those batches itself —
  so the caller that enqueued the message never sees an outcome for it, and a
  denial found there was dropped by `route_one`'s catch-all. Only the
  bypass-the-debouncer path (commands, interrupts) could report a refusal. The
  pipeline now hands refusals from the debounced path to a denial channel the
  gateway drains, and both paths share one `announce_denied` reply, so the
  sender is told either way.

- **Channel instance names now reach routing.** `init_channels` registers a
  channel default under the config **section name**, but the router looked up
  the hardcoded channel **type** baked into message provenance. Only a channel
  section named after its type ever matched, so e.g. `[channels.tg_alice]`
  silently routed every message to the global default agent. Messages now carry
  their instance name, and routing, outbound reply dispatch, session ownership
  and access checks all key by it. `IncomingMessage::channel_key()` is the one
  accessor to use.

- **The desktop Connection form's fields were unlabelled.** The `<label>`
  elements were adjacent to their inputs but never associated (no `htmlFor` /
  `id`), so a screen reader announced three anonymous text boxes and the token
  field — a credential — had no accessible name at all.
- **UI tests inherited the developer's provider credentials.** The gateway
  fixture passed the whole environment through, and `apply_env_provider_overrides`
  inserts a provider from `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` whenever the
  config has none. On a machine with those set, a test gateway started with *no*
  provider still reported a full model list, so "no model configured" was
  untestable and every spec's catalog silently grew an unrelated section. The
  fixture now strips those variables; a UI test owns its gateway's config.
- **The fake provider handed the cache classifier a scripted turn.** A plain
  chat turn makes a non-streaming side call first — `should_use_cache_llm`, an
  LLM yes/no about caching — to the same provider the turn uses. The fake
  provider answered *every* completion from the script and advanced it, so the
  classifier consumed step 0 (the tool call) and the real turn was left with
  nothing; the transcript showed a "thinking" bubble and no tool card, which
  reads exactly like a rendering bug. This was latent: on a machine with
  `ANTHROPIC_API_KEY` set the classifier went to the ambient provider instead,
  so `tools.spec.mjs` only failed where the credentials had been stripped. Side
  calls are now answered separately and never advance the script.
- **The sidebar scroll test needed more than the suite's default budget.**
  Fourteen sequential turns through the real gateway is a minute and a half of
  real work; at the 60 s default the last iteration timed out waiting for
  `composer-send`, which reads like a hang. It sets its own 180 s timeout now —
  the session count is what makes the list overflow, so the budget moves
  rather than the premise.

### Security

- **`glob` 11 → 14 and `minimatch` 10 → 11 in the web workspace, past two
  advisories.** `vite-plugin-pwa → workbox-build → glob@11.1.0` carried
  GHSA-3g3m-2fjr-6pw4 (an `AbortSignal` cancellation bypass that lets a glob
  keep walking the filesystem past its timeout, fixed in glob 14.0.2) and
  GHSA-g3hv-75wg-m249 (globparts amplification in `minimatch`, fixed in 11.0.1).
  `workbox-build` declares `glob: ^11`, so neither fix is reachable by a normal
  update — the override moves `glob@11` to `^14.0.6`, which drags `minimatch` to
  11 with it. Both are build-time only and run on our own tree, not an
  attacker's, but the audit gate reported them on every run.
  Verified behaviour-neutral before committing: `workbox-build` touches glob
  only through `globSync(pattern, {cwd, follow, ignore})`, all of which glob 14
  still accepts, and the built `dist/sw.js` is **byte-identical** under glob 11
  and glob 14 — 348 precache entries, same URL and same revision for every one.
  Drop the override when `workbox-build` accepts glob 14 (7.4.1 is the current
  release, so this is upstream's move to make, not one to re-do here).

## [0.3.23] - 2026-11-26

### Added

- **The landing-page demo now shows the agent driving a real Linux desktop.**
  The clip used to be a screencast of a markdown report, which demonstrated a
  tool and not the claim. The new one is a composite on a single clock: the app
  on the left, the Linux desktop it actually drove on the right — the terminal
  opening, `uname -a` being typed, its output arriving as the run panel fills in
  beside them. One clip serves both themes; re-staging it in dark mode would
  mean a second autonomous run on a metered model, and the frames are evidence,
  not decoration.
- **Fullscreen for the demo clip.** The frame (bar and video together) goes
  fullscreen, not the bare `<video>`, so the window bar travels with it and the
  clip letterboxes against the page colour instead of a black backdrop. The
  icon and label follow `fullscreenchange` rather than the click, so leaving via
  Escape does not leave the button claiming otherwise.
- **A social card, a sitemap, a real 404 and legal pages** on the site. Shared
  links rendered as bare text before: there were no `og:` tags, no sitemap, and
  the footer had no privacy or terms page to point at. `public/` now carries
  `og-image.png` (1200×630, drawn to match the hero), `privacy.html`,
  `terms.html`, `404.html` with root-absolute links, `robots.txt`,
  `sitemap.xml` and a legacy `favicon.ico`. Analytics is Cloudflare Web
  Analytics — cookieless, which is why the site needs no banner.

### Changed

- **A remote desktop is now as usable as a local one.** Driving a Linux
  container over SSH, a `computer_run` cycled through
  activate/screenshot/look and never acted: the remote tree reader returned
  elements with an empty `id`, so element-targeted steps had no address; it
  read the "active" application, which under SSH is nobody, so it got the
  session manager; `display_geometry` answered "unknown", so every screenshot-
  derived click was refused; `launch` blocked until the GUI app exited; and
  window actions were unsupported. All five are fixed — the remote reader now
  stores the same snapshot a local one does, so remote ids resolve identically.
  Two things the model is told changed with it: `ComputerAdapter::target_os`
  means a macOS gateway driving Linux no longer claims to be on macOS and ask
  for `Terminal`, and when `[computer.remote_control] host` is set, this host's
  GUI tool sets (AppleScript, local desktop control) are disabled, because they
  act on the wrong computer.
- **The site is readable and honest.** Nine colour-contrast failures are gone
  (`--color-faint` was 3.3:1 at 12 px; it is `#6f6f80` now, which clears 4.5:1
  on every surface), the footer's `#platforms` link pointed at a section named
  `download` and scrolled nowhere, and below `md` the section links were hidden
  with nothing in their place. **The iOS download card is removed**: it pointed
  at `apps.apple.com/app/syscity`, which carries no numeric id — Apple serves an
  unrelated app rather than 404 — and `lookup?bundleId=net.syscity` returns
  nothing, so there is no listing to link to yet. Lighthouse: accessibility
  95 → 100.

### Fixed

- **A non-streaming Anthropic reply with a `thinking` block no longer fails
  whole.** The parser knew only text, image, tool_use and tool_result, so a
  `thinking` block rejected the entire response — and since an extended-thinking
  model spends its budget thinking first, the reply can be *only* a thinking
  block. That is exactly the shape of the one-token health probe: every probe
  failed to parse, `health_check` reported `Ok(false)`, five of them opened the
  circuit breaker on a provider answering normally, and every chat request then
  died with "All providers failed". Restarting did not help; the probes
  re-opened it.
- **`models.list` no longer waits on the cloud.** A signed-in user with cloud
  enabled had every startup model listing block on a cloud round trip bounded at
  10 s — longer than the 5 s the web client waits. On a slow or unreachable
  cloud the reply timed out client-side, `needsSetup` never resolved, and the app
  sat on StartingScreen while the gateway was healthy and serving. The handler
  now serves whatever the catalog cache holds and refreshes off the request
  path: 10.002 s → 4 ms cold, 2 ms warm.
- **The desktop-run panel shows the run that is actually driving the desktop.**
  Three ways it showed the wrong thing, all in the client's folds: a live run
  had no goal (the panel's header *is* the goal, so it captioned "nothing is
  driving this desktop" above the steps driving it); a finished run held the
  panel, because selection auto-picked the first run ever seen; and a finished
  run could read as interrupted. Separately, clicking New Session left the
  previous conversation's run sitting above an empty page.
- **`clean.sh` covers every regenerable output.** It now reaches the repo-root
  `dist/` (`web/vite.config.ts` sets `outDir: '../dist'`, so the previous script
  cleaned a `web/dist/` that never existed), the wasm example `target/` dirs
  that the root `cargo clean` does not, `lcov.info` and `.e2e-tmp/`. `-d` deletes
  `.demo-capture/` and prints a warning first: the published clip is hand-cut
  and nothing in the repo rebuilds it from those takes.
- **GAIA scoring is per-split.** The generator never passed `--answers`, so the
  wrapper fell back to the validation-Level-1 ground truth and a suite imported
  from any other split scored against the wrong file — with its "no ground
  truth" exit reported as a model miss. The test split is now refused rather
  than imported: its `Final answer` column is `?` for all 301 rows, so a local
  run can only score 0%, and that 0% would read as a failure.

## [0.3.22] - 2026-11-22

### Fixed

- **wasmtime 50.0.3** (from 50.0.2), for RUSTSEC-2026-0587
  (GHSA-f2pq-268w-886c): a WASI filesystem sandbox escape on Windows through a
  drive-prefixed path component. RustSec published it on 2026-11-19 and the
  Security Audit job went red on 2026-11-20 15:43 UTC — six commits before
  v0.3.21 was tagged — with no line of ours changing, which is why v0.3.21
  shipped a tree whose audit fails. The WASI contexts this build creates preopen
  no directories at all (`inherit_stdio` and nothing else), and the advisory is
  Windows-only, so the sandbox it escapes had nothing in it here; the version
  still moves, because `cargo audit` fails the gate on the class, not the
  reachability. `deny.toml`'s duplicate-tree skip named `wasmtime@50.0.2` and
  would have silently stopped matching: it names 50.0.3 now.

## [0.3.21] - 2026-11-22

### Added

- **A tree-less screen can now tell an append from a replacement.** The
  previous entry left this open on purpose: the OCR path had no `prior`, so on
  a screen that publishes no field value, `HELO` followed by `WORLD` typed
  without selecting read back as containing `WORLD` and was reported
  `Confirmed`. The screen still cannot say what the field holds, but it can be
  asked twice — the same horizontal *band* in the frame before the step and the
  one after.
  The band, not the changed box. The box that changed holds only the new text;
  the old text is exactly what did not change and so lies outside it, which
  makes a second read of that box answer `""` for every append — the wrong
  question, answered confidently. `field_band` widens to the full row, where
  both frames hold the old text and the new, and identical neighbours cancel
  between them.
  The verdict is `band_kept_its_old_text`, not the tree path's
  `was_appended`: the recognizer is not obliged to spell the same glyphs the
  same way in two crops, so it never compares a reading with the typed string.
  It asks the weaker decisive thing — the earlier band's reading survives
  inside the later one, the later one is longer, and it has characters the
  typed text does not account for.
  The gate is `needs_prior`, and its first version was backwards: it required
  the reading to have characters beyond the typed text, which is exactly what
  an append does *not* look like from inside the changed box. The extra read
  therefore never happened, and only a real-glyph journey test with models on
  disk caught it — the rule's unit test was green throughout.
  Costs, in `docs/computer-use.md`: two more decodes per tree-less typing step,
  paid only when the typing landed; every failure (budget, timeout, OCR
  unavailable, frames of different dimensions) leaves the existing verdict
  standing rather than downgrading a `Confirmed`; and a replacement whose text
  contains the old text (`cat` → `concatenate`) falls back to "go and look",
  which the tree path does not, because it has the field's actual values.

### Fixed

- **Windows `list_windows` wrote a corrupt line for the one window it most had
  to describe.** The PowerShell `EnumAll()` emitted each window's state as
  `IsIconic(hWnd) ? "1" : "0" + "|||"`. C# binds the conditional `?:` looser
  than `+`, so that parses as `IsIconic(hWnd) ? "1" : ("0" + "|||")`: a
  **minimised** window emitted a bare `1` with no separator and the following
  zoomed field glued onto it (`11` instead of `1|||1`). The taskbar window — the
  exact case the list exists to name, because it is in neither the tree nor the
  screenshot — was the one the line corrupted. Each conditional is now
  parenthesised, and `the_window_state_fields_keep_their_separator` pins it from
  both sides (the parenthesised form must be present, the bare form absent), so
  a later "tidy-up" that drops the parentheses fails.
  Separately, Windows returned only its raw `Windows:\n<pipe lines>` text, so
  the `[minimised]` flag never reached the model — a taskbar window read the
  same as one behind the front window. Windows now parses its own output into
  typed `WindowInfo` records (7-field parser, `data.windows`), exactly as macOS
  does, and prints a count ("Found N windows") rather than the raw lines when
  records exist — otherwise the list would appear twice. If the parser rejects
  every line, the raw text is kept instead of answering "Found 0 windows", so a
  format shift degrades to the old behaviour rather than silently dropping a
  list the model can see. **A text list that cannot carry state is a state
  loss** — the same error as macOS once hardcoding `minimized: false`, on a
  different platform. Linux remains text-only: `wmctrl -l -p` carries no EWMH
  state and reporting `minimised` would need a per-window `xprop`, which is left
  as a stated residual rather than done blind here.
- **Typing into a field that already held text was reported as a success.**
  Both read-back verdicts ended on a containment test — `actual.contains(typed)`
  from the tree, `shown.contains(&wanted)` from OCR — and a field that keeps its
  old contents *and* takes the new text contains the new text. `John` plus
  `Jane` producing `JohnJane` was `Confirmed`. That is exactly the mistake the
  driver prompt warns the model about ("To replace text already in a field,
  select it first … Typing alone appends"), so the one failure mode the prompt
  names was the one the verifier certified. `Confirmed` is not a label: it sets
  the delivery to `DeliveredVerified` (so `retry` is `Unsafe`), clears
  `escalation`, resets `consecutive_failures`, and suppresses the
  `LastStepNotVerified` / `RepeatedFailures` image triggers — a false
  confirmation switches off every recovery the run has.
  The tree publishes the field's value on both sides of the step, so this is
  decidable rather than heuristic: delete one occurrence of the typed text from
  what the field holds now, and if what remains is exactly what it held before,
  the keystrokes went between existing characters. `was_appended` is that test,
  and it covers append, prepend and insert-between. Its verdict is `Partial`
  with a recovery that says the field kept its old contents and to select all
  and retype.
  The same rule now applies to the OCR path, where the tree can still say what
  the field held before the step even when it cannot say what it holds after —
  `judge_read_back` takes a `prior` and holds the reading to the same standard.
  A test asserts the two paths agree on the same facts, because the tree answers
  first and a disagreement would only ever surface on screens where it does not.
  Two costs, both stated in `docs/computer-use.md`: a field with a fixed affix
  (`$` before `12`, reading back `$12`) now reports `Partial` where it used to
  report `Confirmed` — a false negative in the safe direction; and the tree-less
  OCR path, which has no `prior`, keeps the weaker containment answer, because
  nothing there can say what else the field holds.

### Added

- **`list_windows` now names the windows it found.** Every window action —
  `activate_window`, `close_window`, `move_window`, `resize_window`,
  `minimize_window`, `maximize_window`, `get_window_geometry` — names its
  target by a substring of the window title, and `list_windows` was the only
  step that ever produced those titles. It did not deliver them: macOS put
  them in `data.windows` while `render_step` flattened a step to one line and
  `summary_of` cut it at 120 characters, so the model read "Found 3 windows";
  Linux and Windows put them in the step's *message*, which was cut at the same
  120 characters, losing every title past the first window. Either way the
  model could emit `move_window` and had no string to put in `title_pattern`.
  A `list_windows` step now prints its payload: typed records on macOS and
  Windows (with `[minimised]` / `[maximised]`, the only place a Dock-hidden
  window is distinguishable from one behind the front window) and the
  `Windows:` text on Linux. Twenty entries, with the omitted tail counted rather than
  dropped — "there are 5 more" is not the same fact as "that is all". The
  prompt now says to copy a title from that list instead of guessing at one.
  The text path's test fixture is deliberately longer than the 120-character
  cut and was mutation-tested: with the list rendering disabled it fails,
  which a shorter fixture did not.
- **A step past the image allowance says the picture is gone.** A tree-less
  screen attaches a picture on every step — `plan_perception` attaches whenever
  the tree is incomplete — so the default allowance of 15 images runs out long
  before the default ceiling of 30 steps. The run continues on text rather than
  stopping, which is right, but the prompt used to say nothing about it: the
  sentence explaining the image simply disappeared, and the model saw an
  ordinary-looking step and kept planning as if it could see. The other causes
  of a pictureless step (a failed capture, an unreadable tree, a truncated
  tree) are all stated in the prompt; this one now is too, keyed on the budget
  rather than on the model's capabilities so a text-only model is not told
  about an allowance it never had.
  `a_tree_less_run_loses_its_picture_at_the_image_ceiling` pins the behaviour,
  and the assertion was checked in both directions — writing it as "no notice"
  first, watching it fail once the notice landed, then flipping it.
- **The decision maker can name every window action.** `get_window_geometry`,
  `minimize_window` and `maximize_window` existed on `DesktopAction` and in the
  `computer` tool, but had no `WireAction` variant — so the loop's decision
  maker could not emit them, and "put these two windows side by side" was
  unreachable through the loop (the `computer` tool path could already do it).
  Measuring a window is what turns a later `move_window` from a guess into an
  aim, and `maximize_window` is "as large as this display allows" without the
  model having to know the display's size. All seven window actions now parse
  from the wire, covered by `the_window_actions_parse`. The remaining wire
  difference is deliberate and five items long: process control and system
  queries are not step-by-step UI decisions.
- **Restoring a minimised window now works on macOS and Linux.** Wiring
  `minimize_window` through the decision maker exposed a one-way door:
  `activate_window` on macOS ran `set frontmost of (first process whose name
  contains …)`, which raises the *application* and leaves a minimised window in
  the Dock — so the model could hide a window and never get it back, and the
  title it was given by `list_windows` was matched against a *process name*. It
  now matches the window title first, sets the window's `minimized` back to
  false (the same System Events property `minimize_window` writes, rather than a
  second spelling through `AXMinimized`), and raises the restored window; the
  process name survives only as a fallback. On Linux, `activate_window` sent
  only `_NET_ACTIVE_WINDOW` — a request a window manager without a pager may
  ignore — and now sends `windowmap` first, the direct inverse of
  `windowminimize`'s unmap; the two halves report independently, and only both
  failing is a failure. `list_windows` on macOS also reports each window's real
  minimised state (it was hardcoded `false`), so "the window vanished" and "the
  window is behind the front one" are no longer the same observation — both are
  off-screen to the tree and the screenshot, and the restore action is the only
  thing that can tell them apart.
- **A hover's tooltip is cleared for the model.** A `hover` probe leaves the
  pointer on the control — that is what makes the measurement — and everything
  the probe opened (tooltip, highlight, fly-out menu) is drawn into every later
  capture, including the frame the next decision is made from. The prompt used
  to carry this as a rule ("after a hover, move the pointer away"); a rule is
  something a model can forget, and a model that forgets cannot tell, because
  the tooltip looks like part of the screen. The session now records the
  pointer as resting on the probe and, before the next non-pointer step,
  parks it at a corner of the display layout (avoiding the control's own
  bounds when the platform published them, and respecting `allow_apps`). A
  `pointer_move` is already the move-away and a second `hover` re-aims the
  pointer, so neither is preceded by a park. A 200 ms pause after the park
  (still inside the step budget) lets a tooltip's fade finish, so the step's
  own baseline is not captured mid-dismissal — a dismissing tooltip is a
  screen change outside the action's aim, and it would turn a real `Failed`
  into `Unverifiable`. The park's point is reported in
  the step's `data.pointer_parked`; a park that fails is logged and the step
  runs anyway — a frame with a stale tooltip is worse, but refusing to run
  because the clean-up failed is a broken run.
- **A Vision tab in settings.** Everything `[computer.vision]` decides is now
  editable without hand-editing the config: the input mode, the API rung's
  provider and model (picked from the models already configured), the OCR
  preset, the model directory and the per-lookup timeout. The preset row
  reports whether *that preset's* files are on disk, since english models do
  not mean a chinese screen can be read, and it says so before the first use
  rather than after a run that read nothing.
- **`config.set` accepts the API rung.** `computer.vision.provider` and
  `computer.vision.model` were readable but had no write path, so a client
  could select `mode = "api"` and have no way to configure the backend that
  mode uses. Both trim, both treat an empty string as "clear" rather than
  storing `Some("")` — a blank provider with a set model would otherwise pass
  `has_api()` and hand the resolver a source that cannot answer.
- **The OCR recogniser is configurable.** `[computer.vision].ocr` picks a
  named preset — `ppocrv3-en` (97 classes, the default) or `ppocrv3-ch`
  (6625 classes, CJK) — instead of hardcoding english. Each preset carries its
  own detector, recogniser and dictionary, and the class count is checked
  against the dictionary at load. The four engine caches tag their engine with
  the preset that built it, so a switch applies to the next frame and a switch
  back does not reload. "OCR is installed" is now asked per preset: english
  models on disk no longer mean chinese can be read. Unknown spellings are
  refused at write time rather than silently falling back at load.
- **A close-up.** `screenshot` takes a region, so the model can look at what
  the detector's fixed 640-wide view erased rather than living with it. The
  crop's boxes come back in screen points — `CoordinateSpace::for_region` maps
  them, and the scaling uses the region's points, not the picture's encoded
  pixels, which are two different numbers on a Retina display.
- **`hover` and `pointer_move`**, as a pair. A hover exists to answer "does
  this control react to the pointer?" — a question an `enabled` flag cannot
  answer, because the platform may not publish one. It is verified at the
  pixel rung only; the accessibility rung would press the thing it is merely
  looking at. The move-away is part of the gesture: the tooltip a hover opens
  covers the next frame.
- **Drag, wait, the clipboard pair, and the window quartet** — list, close,
  move, resize — in the desktop action vocabulary, and **several actions per
  step**. A step may carry `actions: [...]`; all but the last run unobserved,
  which is the settle-and-capture cost the batch removes, and the last is
  observed so the next decision sees where it ended up.
- **Sensitive UI is marked, everywhere it is found.** One detector marks the
  accessibility tree, the visual scan and a close-up alike, so the "never type
  into `[sensitive: …]`" rule in the prompt finally has something to bind to.
- **Typing is confirmed off the picture on a screen with no tree.** Read-back
  used to require the tree to name exactly one editable field, which is the one
  thing a tree-less app cannot do — so "type, then look to check" was
  unavailable on exactly the screens it was written for. With no editable field
  in the tree, the change between the frame before the typing and the frame
  after it now names the box to read: one text-shaped region is the field, and
  the crop goes through the same OCR-and-compare. Two changed boxes, a change
  covering half the screen or more, or a truncated region list are refused —
  each is a case where the box cannot be attributed to this typing. The verdict
  is still a boolean: the reading never leaves the verdict.

### Fixed

- **A slow model download is no longer mistaken for a broken one.** The
  downloader had a 300-second *total* deadline. On a link slow enough to be
  believable — `hf-mirror.com` answers a proxied request with a redirect to
  `huggingface.co`, and the detector came through at about 55 KB/s — the
  88 MB detector was cut off three quarters of the way through and the failure
  read as "the model is not downloadable". The deadline now applies per read
  and resets on every successful one, so a slow download finishes at any speed
  while a dead connection still fails in half a minute. Verified end to end:
  a fresh directory fetched all four chinese-preset files (128 MB) in 16
  seconds with no proxy.
- **The bundled ONNX Runtime was silently running these models on CoreML.**
  `ort`'s `Session::builder` sets the EP selection policy to `MaxEfficiency`
  (`PreferNPU`), so on macOS ONNX Runtime registered CoreML for the CRNN
  recognizer's squeeze-and-excitation branch — and computed something else
  there. Every input wider than roughly 320 px decoded as all-blank, while the
  same bytes read correctly through the CPU provider. The 6625-class chinese
  head was wide enough to hit it; the 97-class english one was not, at any
  width tried (up to 4096). Pinning the policy to `PreferCPU` makes the two
  agree bit for bit. Note that `with_execution_providers` cannot fix this: a
  manually registered EP runs alongside the automatically selected one, it
  does not displace it. `scripts/check-ort-cpu-pin.sh` now fails the build
  when a session is built outside the pinned helper, when a builder does not
  set the policy, or when the helper loses it.
- **A vision-capable model is no longer recorded as text-only.** The catalog
  decided "can this model see?" from a table of model-id patterns, and
  everything the table did not recognise — `qwen3.7-plus`, `kimi-k2.6`,
  `gpt-5.4-mini`, a user's deployment name — was written down as text-only, so
  a computer-use run on it attached no screenshots at all. The pattern table
  still answers when an id names a family it knows (`gpt-4` stays text-only
  even on a vision-capable provider), and otherwise the provider's preset
  answers, which is the only place a vendor's capability is stated by hand. A
  provider that is not a built-in preset is still not assumed to take images.
- **An action that did not happen is no longer reported as one that did.**
  Every adapter built its result from the tool's output and ignored the tool's
  own success flag, so a script that raised, a window that matched nothing, and
  a drag that had to recover its button all came back green. The macOS drag's
  Release Guard report was unreachable outright — it read the `applescript`
  tool's JSON envelope instead of the script's answer, so a drag that left the
  button down was reported clean. `resize_window` also refuses a zero
  dimension: X11 errors on it, System Events accepts it, and a zero window
  cannot be seen or found again by the model that asked for it.
- **A refused action ends its batch.** A refusal is recorded `Unverifiable` —
  nothing was delivered, so nothing failed — and the batch break tested only
  for a verification failure. A refused click in the middle of a batch used to
  run every action after it, on a screen those actions assumed it had produced.
  The break now reads `ActionEffect::Refused` from the step's evidence; the
  verdict stays `Unverifiable`, so a run of refusals still cannot trip the
  auto-rollback threshold.

### Changed

- **A drag still cannot be watched in progress, and the docs no longer imply
  it can.** The perception plan listed a slider, a scrollbar and a marquee as
  "`drag` plus a look while dragging"; there is no look while dragging, in the
  protocol (`Drag { from, to }` has no press/move/release decomposition) or in
  any platform (each drag is one script from `leftMouseDown` to `leftMouseUp`,
  and the release guard that keeps the button from being stranded is exactly
  what a mid-gesture exit would defeat). The prompt's substitute — drag
  roughly, look where the thumb landed, drag again by the remainder — is what
  a person does, and `docs/computer-use.md` §6.2 now records that instead of
  implying a mid-drag re-look exists.
- **A tree-less screen keeps its picture.** The tree is an index there, not an
  answer: the screenshot used to be withdrawn whenever the scan succeeded,
  which left the model holding less than the screen contains and no way to ask
  for a closer look at it.
- **wasmtime 50.0.2** (from 50.0.1), for eight advisories patched in that
  release — a stale GC heap base pointer, host aborts and panics reachable
  from a guest, and unbounded host memory through empty writes to
  `AsyncWriteStream`.

## [0.3.20] - 2026-11-13

### Changed

- The sidebar's three fixed entries — New Session, Extensions, Knowledge Base —
  no longer scroll away. They sat inside the session list, so a long history
  pushed the three always-relevant entries off the top; they are now a fixed
  block and only the sessions scroll.
- The first turn no longer pays for the embedding model. The GGUF weights are
  ~600 MB and took 23.6 s to load, all of it inside the first message's memory
  retrieval; the gateway now warms them at startup, and the first search finds
  the model already loaded.
- One query expansion per turn instead of two. Memory recall expands the query
  with an LLM (~2 s) and the knowledge-base search ran its own expansion of the
  same query; the expansion is now done once and shared. An empty knowledge-base
  collection is skipped entirely instead of being embedded and searched.
- Short first messages are titled from the message itself. The fallback title is
  the first six words, so a message that already fits was paying a full
  completion (~1.4 s) to have the model repeat it back.
- The startup screen is a real screen: the product mark, a larger spinner and
  "Starting Syscity / Connecting to the gateway…", with a second line after
  six seconds explaining that the gateway is still bringing up agents and
  tools. It used to be a bare 24px spinner with no way to tell starting from
  stuck.

### Fixed

- A render error no longer blanks the window. React had no error boundary, so
  any throw during render — a malformed tool result, a document that fails to
  parse — unmounted the whole tree and left an empty `#root`, indistinguishable
  from the app having died and recoverable only by restarting. There is now an
  outermost boundary plus per-area ones (chat, message list, document preview)
  that show what failed and re-render on "Try again".
- `ToolCallPart` no longer renders a conditional hook. `showContent` was
  declared inside `if (nonCollapsible)`, so a tool part that switched shape —
  or a reused component instance showing a different tool — changed the hook
  count mid-life, which React reports as "rendered more hooks than during the
  previous render" and answers by unmounting the subtree; that was one route
  to the blank window. It is now declared unconditionally.
- Closing the window hides it instead of destroying the WebView (macOS). tao
  answers `windowShouldClose:` with `NO` and Tauri reacts by tearing the page
  down while AppKit keeps the window, leaving a white frame that cannot be
  dismissed without Force Quit. The close request is now intercepted and the
  window hidden; the dock icon and the tray's "Show Window" bring it back,
  "Quit" still exits. Other desktop platforms keep the platform default.
- Quitting no longer aborts with `Abort trap: 6` when the local GGUF embedding
  model is configured. llama.cpp leaves its Metal residency sets populated in
  process-static state, and their destructor asserts when it runs at `exit`.
  The desktop shell sets `GGML_METAL_NO_RESIDENCY` before the first model load,
  which is the upstream escape hatch for exactly this teardown.
- A message is stored once per turn and reaches the model once. Every user and
  assistant message was written twice — through `MemoryManager::remember_message`
  and again through the chat-history store it already wraps — and the user
  message was persisted *before* the history was re-read, so it came back as
  replayed history and was then appended again as the live message. A single
  "hello" reached the model three times and left four rows for one turn.
- Eval runs no longer write into the real profile. The runner now uses a
  throwaway `SYSCITY_HOME`, and the standalone harness points the personality
  files and the agent workspace at a private temp directory. Before this, a
  regression fixture's "我叫李四，今年28岁…" became the live `USER.md`, and an
  adversarial task wrote its own prompt text into `workspace/memory/YYYY-MM-DD.md`,
  which every later real session loaded as remembered context.
- The desktop app opens links in the user's browser again. Under the Tauri
  WebView `window.open` is a no-op — WKWebView refuses a new window unless the
  host registered an `on_new_window` handler, and nothing navigates, silently.
  That made "Sign in to Syscity Cloud" spin forever: the OAuth flow never
  started, so no result could ever come back to end the poll. Cloud sign-in,
  the console/recharge links, the re-login card and MCP authorization now hand
  the URL to the host (`shell:open`, scoped to `http(s)`) instead, and a
  capture-phase listener routes every other `target="_blank"` anchor — links
  inside assistant messages included — the same way. A browser, where the
  gateway serves the SPA itself, keeps `window.open`: the popup's
  `postMessage` back to the opener is part of that login flow.
- A failed hand-off now reports itself immediately instead of leaving the
  button spinning for the three-minute timeout.
- The desktop build embeds the web assets. The window loads the SPA over
  `tauri://`, so nothing missed them — except the OAuth return the browser
  visits at `/cloud/login/callback`, which the embedded gateway serves over
  HTTP. Without the feature it looked for `dist/` next to the app, found
  nothing, and answered "Build not found".
- The macOS titlebar no longer overlaps the sidebar header: the logo moves
  from `pl-[72px]` to `pl-[88px]`, clear of the third traffic light, and gains
  a gap before the app name.
- The composer has a permission-mode picker. `sessions.set_mode` already
  existed (and the TUI's `/mode` used it) but the web UI never called it, so the
  four modes — ask-when-needed, auto-approve edits, plan (read-only) and bypass
  — were unreachable from the app. The picker sits next to the model selector,
  reads the session's real mode from `sessions.get_mode`, and follows
  `session.mode_changed` when another client switches it. (`sessions.list`
  carries the same field, but only for sessions the store knows about; the
  composer's own conversation has an override long before its first message
  creates a row, so the picker would have reset to "default" after a reload
  while the gateway still ran it in plan.) The read also reports
  `allow_bypass`, so a mode the gateway would refuse is shown greyed out with
  the reason instead of failing when clicked. It is deliberately ephemeral,
  matching the gateway: the override lasts until the daemon restarts.
- The approval dialog offers "Always allow". The gateway already accepted
  `remember: true` on `approvals.approve`, writing a `[permissions].allow` rule
  so the same call is not asked about again; the UI had no way to send it.
  Deferring is no longer offered as a third answer: the "Later" button read as
  a decision next to Approve and Deny, but it only hides the modal and the
  agent stays paused. It is now a top-right × (and Escape), with a tooltip and
  a help line that say it is not a decision — the request stays pending until
  you answer, it times out after five minutes, or you act from the sidebar
  badge, which now actually reopens it. The badge also no longer counts
  completed approvals: the queue is reconciled against `approvals.list`, and a
  re-announced approval is no longer queued twice.
- Pending approvals are counted in the titlebar too. The sidebar badge
  disappeared with the sidebar — a collapsed rail, a closed phone drawer or a
  full-screen page all hide it — leaving an agent that looks idle. The same
  count now sits in the titlebar's right cluster after the profile button, and
  both open the same queue.
- Bypass can be switched on from the permission picker. The gateway already
  accepted `permissions.allow_bypass`, but the only way to set it was to edit
  the config file; the greyed-out bypass row now offers to turn it on and
  switch the session to it in one step (needs the admin scope).
- A turn that is still running after a reload is still shown as running. A
  reload or reconnect mid-turn left the page with no spinner, no Stop and no
  sign the agent was working: the client had lost its local run state and
  assumed an idle conversation. The gateway now records active turns
  (`AgentState::active_turns`, marked where a turn begins and ends rather than
  inferred from a trailing event) and reports them through
  `sessions.status {session_id}` and a `running` field on every `sessions.list`
  row; the page asks on history load, on session switch and on connect, and
  re-opens a live bubble for a turn it did not start.
- A denied tool call no longer renders as a success. A call refused at the
  approval dialog, blocked by a policy rule, or failed outright showed a green
  "done" card: the agent loop wraps every tool error as "Tool execution
  failed: …", and the check only recognised "Error:" and "error" prefixes.
- A desktop sign-in ends on a page that says so, instead of navigating to the
  gateway. The desktop shell opens the OAuth flow in the system browser, where
  there is no `window.opener`, and the callback page fell back to
  `location.replace("/")` — landing on the gateway SPA, which showed a failed
  sign-in. The UI now says which flow started it (`desktop` / `popup` / `tab`),
  the gateway whitelists that value before splicing it into the console's
  redirect, and the callback either stays on a "you're signed in, you can close
  this window" screen, closes itself, or returns to `/` as before.
- A signed-in profile button no longer renders as a broken image. A remote
  avatar that failed to load (no network, or a CSP that blocked it) showed the
  browser's missing-image glyph on a 24px button. It now falls back to the
  account initial, and the CSPs permit `https:` images so a real avatar loads
  at all.
- Aborting a turn releases the approvals it was waiting on. A tool call
  suspended on a human approval belongs to that turn; the abort cancelled the
  session but left the approval queued, so it stayed in the UI for the whole
  timeout and the call behind it waited out the same five minutes.
- A message list that recycled a component no longer unmounts. `MessageBubble`
  declared six hooks *after* `if (isUser) return`, so a user bubble rendered
  seven hooks and an assistant bubble twelve. The message list reuses instances
  by index, and when a different role landed in a recycled slot React counted
  the change as "rendered more hooks than during the previous render" (#310) —
  the "This part of the page could not be displayed" card, with every tool call
  in the turn stuck at "Running". All hooks are now declared before the branch.
- The live "Thinking… (N s)" counter counts up instead of oscillating. Its
  start time was `message.timestamp ?? Date.now() - 5000`, re-derived on every
  render, so each re-render re-based the epoch: the counter climbed past ten
  seconds and snapped back to about five, over and over. The live message now
  carries a timestamp stamped once at creation, and the bar anchors to it.
- Double-clicking in the chat no longer selects the titlebar and sidebar
  labels: both are `select-none` now, and the one editable field inside the
  sidebar (the agent rename box) opts back in.
- A cached turn is now persisted like any other. The response-cache hit path
  had its own copy of the message-writing code and called `store_message`
  directly, so a cached reply was never indexed for session search and never
  invalidated the context cache. It now goes through `persist_user_message` /
  `persist_assistant_message`, and `tests/message_persistence.rs` drives
  `Agent::process_message` twice to assert one user row and one assistant row
  per turn on both paths.

### Added (gates)

- `scripts/check-toolchain-parity.sh`, run by the pre-commit hook and CI. The
  local CI mirror invoked `cargo +stable` while CI pins 1.97; on a developer
  machine `+stable` is a newer release, so the mirror failed on ten lints CI
  never reports. Every `cargo +<name>` in `scripts/` must now name the pinned
  channel, and the pin must agree across `rust-toolchain.toml`, `Cargo.toml`
  and every `toolchain:` line in `ci.yml`.
- `scripts/check-disk-space.sh`, which the mirror runs before its first build
  and the coverage job runs before instrumenting. A full filesystem kills the
  linker, and cargo reports it as "could not compile" in unrelated modules —
  five checks went red in one run for this before anyone read `errno=28`.
- `tests/repo_gates.rs` holds the gates themselves to the same standard: the
  parity and disk scripts must be able to fail *and* pass (a gate that only
  ever passes is coverage that does not exist), the pre-commit hook must still
  call `staged-checks.sh` / `gate-integrity.sh` / `audit.sh`, and every script
  `ci.yml` invokes must exist.
- Environment-dependent E2E tests now probe instead of assuming. The macOS
  screenshot journeys skip with a stated reason when `screencapture` cannot
  read the display (no Screen Recording permission), matching what
  `browser_chat_tests` already did for Chrome; before this they failed as if
  `macos_screenshot` had regressed. The probe itself is unit-tested so it
  cannot silently answer `false` forever.
- The UI now has a browser test suite. The Rust e2e suite proves the event
  sequence but not the screen, and the two worst bugs in this UI had a
  perfectly correct event stream behind them (a hook-order error that blanked
  the message list, a reloaded page showing a running turn as stopped).
  Playwright specs now drive the real gateway with a scripted
  OpenAI-compatible provider, each test on its own private home and port, and
  the elements they assert on carry stable `data-testid`s (`pnpm test:ui` in
  `web/`).

## [0.3.19] - 2026-11-11

### Changed

- The marketing site no longer carries a pricing/plans/credits section: the
  three plan cards and the "试用 Syscity 云端" call to action are gone, leaving
  the nav button and the footer link as the only way to the cloud.

### Fixed

- The `Android APK` job pins its JDK (`actions/setup-java`, Temurin 21). The
  job used to rely on whatever JDK `ubuntu-latest` shipped, and the image has
  moved to 25, which Gradle 8.14.3 refuses to run on: `Unsupported class file
  major version 69` inside Kotlin's semantic analysis. 21 is inside both
  Gradle's supported range and AGP 8.11's floor.
- `tests/tui_pty.rs`'s resize test waits for the repaint rather than for the
  first byte after the resize. ratatui's `Terminal::resize` clears the whole
  screen (`ClearType::All`) when the width shrinks, so that first window could
  legitimately hold only a clear sequence and a newline — which is what failed
  the `Test` job on CI (`both the status row and the composer survived the
  resize: "\n"`) while passing locally.
- The shell tool now creates its default working directory when a fresh root
  has not laid it out yet. A missing `~/.syscity/workspace` (or a test root's
  `<root>/workspace`) made every fenced command fail with
  `Execution failed: No such file or directory` on macOS, where the Seatbelt
  runner — unlike Linux's Landlock and Windows' AppContainer — never created
  the fence root. An explicit `working_dir` is still left alone: a path the
  caller named and that does not exist is a fact about its command.
- `tests/computer_contract.rs` builds again: the three `SettleConfig`
  initializers gained the `min_window_ms` field they were missing since
  `12ddbd4d`, which had been failing the `Test`, `Test (macOS)` and
  `Code Coverage` jobs since 2026-11-09.
- The Seatbelt group-kill test's 300 ms timeout was shorter than the time a
  loaded runner needs to exec the sandboxed shell, so it asserted on output
  that had not been produced yet and failed intermittently on a full-suite run.
- The `Security Audit` job is green again. `cargo audit` was failing on
  `RUSTSEC-2026-0459` (SQLite `CVE-2026-119375`: a crafted database + `-wal`
  pair can make queries return uninitialized page-cache memory), published
  2026-10-30. The bundled SQLite is 3.46.0 and the fix needs
  `libsqlite3-sys >= 0.39.0`, which `sqlx-sqlite 0.9.0` cannot reach — it pins
  `<0.38.0`, and every release inside that window bundles a pre-3.54 SQLite
  (0.37.0 → 3.51.3, 0.38.2 → 3.53.2). Waived with the reasoning written out in
  both `.cargo/audit.toml` and `deny.toml`, tracked in #259, and removed the
  stale `RUSTSEC-2024-0320` waiver for `yaml-rust` (no longer in the graph at
  all, so `cargo deny` had been reporting `advisory-not-detected`).

## [0.3.18] - 2026-11-11

### Highlights

- **The phone is a first-class platform.** Android and iOS move out of
  `src/computer/platform/mobile/` to sit beside `linux`, `macos`, `windows`,
  `x11` and `wayland`, and with them comes the whole working set a real phone
  task needs: read a screen as text, rows or form fields; find a control the tree
  cannot name and show where it is; turn a wheel picker in one call; read only
  what changed since the last screen; say where a tap is as a fraction; ask
  before a tap that cannot be taken back; press a control, then a finger, then
  the shell; run several steps in one call; and end an app only when nobody else
  is holding it.
- **Cua Bench is scored on this machine, honestly.** `bench/cua/` runs syscity as
  the agent inside a `cua-bench` sandbox and reports two numbers instead of one:
  **0.926 raw / 1.000 reachable** on the latest full run, beside a documented
  run-to-run spread of 0.838–0.926. Five `drag-drop` variants are the only
  failures, and the environment cannot deliver them at all (see the catalog
  doc), so raw and reachable are kept apart rather than silently reconciled.
- **A desktop action is judged by what changed on screen.** Three faults that had
  been hiding each other are fixed: the element diff drowned in its own noise
  when sibling widgets were identical, a repaint that had not landed yet read as
  "no change", and a click that landed outside the window read as one that
  worked. Separately, the duplicate-call guard no longer treats a repeated
  desktop action as a duplicate call — the screen it acts on has changed.
- **The tool schema is tiered.** Six core tools stay advertised and eighteen more
  sit in seven task-shaped groups, opened by `list_capabilities`. The system
  prompt names every closed group, so the model can ask for a tool it cannot yet
  see; a closed group hides a schema, never a capability.

### Added

- **`android_extract`**: read a screen as `text` (labels in reading order,
  deduplicated, cut at 50k characters with an explicit `truncated`), `list`
  (rows grouped by vertical extent overlap, not by centre — a tall label and a
  short icon in one row have centres far apart), or `form` (one entry per input
  field with the label found to its left or above, a kind inferred from it, and
  the current value; a password field's contents are never returned).
- **Tool groups and `list_capabilities`** (`src/tools/`): groups are declared by
  the platform set, because what belongs together is a fact about the set, not
  the tool. A set that declares nothing has no tiering. An opened group stays
  open host-wide — the phone is one device.
- **Mobile CI** (`.github/workflows/`): `android` builds the debug APK on
  `ubuntu-latest` and `ios-unsigned` builds with `--no-sign` on push. Nothing in
  CI compiled the phone builds before this.
- **`bench/cua/`**: the Cua Bench glue — `sycity_agent.py` (one `bench run` per
  task, acting live), `cua_bridge.py` (the OSWorld VM protocol answered from
  inside the sandbox), `atspi_xml.py`, `pyautogui_shim.py`, `ceiling.json` and
  `score.py`. The ceiling is machine-readable because "how much of this
  environment works" is a fact a score cannot tell you by itself.
- **`docs/computer-use-benchmark-catalog.md`**: which Computer Use benchmarks
  exist, which run here, and which cannot — with the `/dev/uinput` finding
  behind `drag-drop` written down with the commands that produced it.

### Changed

- **`src/computer/platform/mobile/` is gone.** Android and iOS now sit under
  `src/computer/platform/`; `platform/common.rs` keeps the genuinely shared part
  (running a child and reading back status/text, bytes or a timeout), and
  `platform/android/adb.rs` takes everything that never related to iOS.
- **The action judgments are shared across device sets** rather than duplicated
  per platform, so a phone and a desktop answer "did this tap land" the same way.
- **wasmtime 50.0.1**, and zip 9.1.2 in place of the 0.13 line that carried the
  zstd advisories. Three crates that could not compile for iOS are gone.

### Fixed

- **A click outside the window no longer reads as one that worked.**
  `click-button` v5/v6 were lost to a coordinate AT-SPI published but the window
  had cropped: the node is flagged `visible` but not `showing`, and the click
  lands on the bare desktop behind it. `atspi_xml._bounds` withholds it.
- **A closed `<select>`'s options publish their real boxes.** They were all
  reported at the combo box's own coordinates, so a click meant for "Banana"
  landed on the combo box and closed the menu.
- **A webview text field's value is read from `queryText()`.** WebKitGTK's
  `entry` raises `NotImplementedError` from `queryValue()`, so no webview field
  ever published a value — which silently disabled the tree half of typing
  verification and left the pixel diff, which cannot see a 43-character edit.
- **The element diff no longer drowns in its own noise.** Pairing is one-for-one,
  so 18 identical `button "Applications"` siblings stop generating 18 bogus
  `added:` lines and spending the per-list quota on panel churn.
- **One `Content-Type` per request.** `reqwest`'s `.header()` appends, so a
  provider registering `Content-Type` in `extra_headers` sent two; DeepSeek
  answers that with `415 Unsupported Media Type`, which read as a model fault.
- **A repeated desktop action is not a duplicate call.** That guard was written
  for a model looping on a failing `grep`; a desktop tool's arguments do not
  describe the screen it acts on.
- **The lock holder is spawned from a path that still exists**, riding out
  `ETXTBSY` when it does not yet.

## [0.3.16] - 2026-10-30

### Highlights

- **Computer Use can be scored on a public benchmark.** `syscity bench run`
  drives a remote desktop over OSWorld's HTTP desktop contract, `bench serve`
  steps one action at a time so the harness's own loop decides when the next
  observation is taken, and `bench probe` checks a VM's endpoints in seconds
  instead of three model rounds into a scored task. The OSWorld glue, the plan,
  the host runbook and a one-command KVM provisioning script land together.
- **The desktop tools act on structure, not just pixels.** Elements are
  addressed by snapshot id and by platform id, the action ladder escalates from
  accessibility to pixels to the keyboard only when a step is *observed* not to
  have taken effect, every step is verified, and a fourth rung acts inside the
  conversation's own browser page by role and accessible name.
- **The x86_64 Linux CLI is built on Ubuntu 22.04.** The release binary's glibc
  floor drops from 2.39 to 2.35, so it starts on every 22.04 machine — the
  benchmark host included — instead of only on 24.04.

### Added

- **`syscity bench run`**: one Computer Use task against a remote desktop.
  `OsworldDesktop` implements `ComputerAdapter` over the VM's HTTP service
  (`/screenshot`, `/accessibility`, `/screen_size`, `/execute`), so the action
  ladder, element ids and effect verification run unmodified — they are what the
  benchmark is supposed to measure. The agent's tool set is only
  `computer`/`screen_state`/`time`/`todo` (shell, file, browser and web act on
  the host, not the VM) and pre-approved, because no human answers approval
  prompts; the result file is the schema the Python glue reads. A fake VM covers
  the cache-and-invalidate rule, AT-SPI parsing, stale ids and action codegen.
- **`syscity bench serve`**: the step protocol. syscity sends one pyautogui
  snippet over stdout, blocks until the harness has run it, and only then looks
  at the screen — the ordering OSWorld's own loop has. In step mode `/execute`
  is never called, and a test asserts it. Logging for bench subcommands now goes
  to stderr, because stdout is the protocol's channel; the test holds that line
  with the real binary.
- **`syscity bench probe`**: `/screen_size`, `/screenshot`, `/accessibility` and
  (with `--execute`) a read-only snippet through `/execute`, reported per
  endpoint in seconds. Failures name the endpoint and exit non-zero; an empty
  accessibility tree and a screenshot whose size disagrees with `/screen_size`
  are warnings, because neither stops a run but both change how the agent works.
- **OSWorld glue and a runbook** (`bench/osworld/`): `run.py --mode
  replay|step` joins OSWorld's evaluator to syscity's own observe/act loop,
  with `--split`/`--domain`/`--ids`/`--resume` and a per-run `summary` that keeps
  infrastructure errors out of the denominator. `docs/computer-use-benchmark.md`
  is the plan, `docs/osworld-kvm-server.md` the host runbook, and
  `scripts/osworld-bench-setup.sh` provisions a KVM host in one idempotent
  command (dependencies, Docker, OSWorld, the 12 GiB VM image, this release's
  binary and the `bench/` glue, then the container self-check and probe). It
  downloads the published tarball and verifies its checksum, so the host needs
  no Rust toolchain; `--from-source` still builds instead.
- **Element addressing and an action ladder** (`computer/element_index.rs`,
  `computer/session.rs`): snapshots carry a monotonic id and every element a
  `s{snapshot:08x}:{path}` id; ids from an earlier snapshot are rejected as
  stale rather than remapped. Actions escalate `ax_action` → `pixel` →
  `keyboard`, and only an observed `SuspectedNoop` escalates — `Unverifiable`
  stops instead, so a click that could not be checked never fires twice.
  `ComputerSession` is now the one step engine (settle, three-state
  verification, failure accounting, rollback, reflection, sensitive-UI
  scanning); `ComputerUseLoop` delegates to it instead of keeping a copy.
- **The ladder reaches the page, the role and the background.** A fourth rung
  asks the conversation's own browser tab, by role and accessible name, through
  a fresh ARIA snapshot — no name match means no action, never a neighbouring
  control. Screenshots report the display geometry they were taken on and every
  coordinate-taking tool says which space it is in, so a click on a scaled or
  secondary display lands where the box was. `ActionEffect::{Partial, Refused}`
  separate a half-done step from one the platform declined; refusal is terminal.
  `delivery: "background"` acts through accessibility scripting without taking
  the screen, and refuses with the reason when only an input-layer mechanism
  exists.

- **GAIA Level 1 benchmark.** The official `question_scorer` is wired through the
  eval harness. The 53-task × 3-trial baseline was 70.4% (112/159); after the
  determinism, retrieval and OCR work below, a repeat run scores 78.0% (124/159),
  with tasks passing all three trials rising from 29/53 to 33/53 and zero-pass
  tasks falling from 8 to 3. Both runs are recorded in `evals/ledger.md`. See
  `docs/benchmark.md` §M2 for the method and the failure breakdown.
- **`web_search` can read the pages it finds.** `fetch_top: N` fetches the top N
  results in the same call (through `web_fetch`, so the SSRF guard applies), and
  `depth: "advanced"` asks the provider for full page text where supported
  (Tavily `search_depth` + `include_raw_content`). The result cap moves from 10
  to 20.
- **`image` reads text out of images** via the local RapidOCR models when the
  `vision` feature is on: the tool now returns recognized text in reading order
  alongside the existing metadata, instead of dimensions only. The OCR models are
  resolved on their own, without pulling the OmniParser detector.
- **OCR decodes with the model's own dictionary.** The recognition model emits
  class indices, so the english PP-OCRv3 dictionary is downloaded and pinned to
  the model; a class count that does not match it is an error, not a guess.
  Detection boxes expand by `ratio·area/perimeter` (the standard DBNet unclip)
  and long lines are no longer squeezed into a 1600 px recognition input, which
  is what made dense document screenshots read as fragments.
- **Suite summaries report task-level outcomes**: all trials passed / at least one
  / zero, with the zero-pass task ids listed. Trial-level rates hide flakiness.
- **Eval runs inherit the caller's proxy** through the new
  `AgentConfig.tool_environment`, so shell `curl` in an eval can reach sites that
  need it.

### Changed

- **The x86_64 Linux CLI is built on `ubuntu-22.04` from the new `linux-amd64`
  feature profile**, which pins the binary's glibc floor at 2.35. Built on
  `ubuntu-latest` (24.04) it required GLIBC_2.39 and could not start on Ubuntu
  22.04 at all — including the OSWorld benchmark host, whose runbook installs
  the released binary. The profile is default features plus `cloud`, minus
  `vision`; the arm64 Linux CLI and both macOS CLIs keep `vision`.
- **The benchmark setup script installs only runtime packages by default**, and
  declares `libgomp1`. It used to pull the full build-dependency set (clang,
  llvm, the X11/atspi headers, CMake) on every host, although the download path
  compiles nothing; those now come in only with `--from-source`. `libgomp1` is
  the release binary's one undeclared runtime dependency — llama.cpp links
  OpenMP — so on a minimal host `syscity --version` failed with
  `libgomp.so.1: cannot open shared object file` until it was installed.
- **Eval runs are deterministic and less budget-bound**: temperature 0.0 (was
  0.7), 60 tool iterations (was 30) with a soft "wrap up" reminder at 70%, and a
  system prompt built from the registered tool list (it previously named five
  tools that were not registered).
- **Eval runs state the answer contract explicitly.** The appended prompt now
  says the `FINAL ANSWER:` line is read by an automatic checker, not a person:
  the value alone, no unit, no explanation, no parentheticals, lists in the
  requested order with repeats kept. On the GAIA run that motivated it, ~10
  failing trials were answers the model knew but wrapped in prose or units
  (`22 years` for `22`, `No — Earl cannot do it; …` for `No`). Measured on the
  9-task subset drawn from those: 40.7% → 81.5% over 3 trials each, 7 tasks up,
  none down.
- **`web_fetch` retries transient failures once** and tells the model when a page
  looks JavaScript-rendered, instead of returning an empty body as if the page
  had nothing to say.

- **MSRV is now Rust 1.97** (was 1.95), required by wasmtime 50. `Cargo.toml`,
  `rust-toolchain.toml`, the CI workflows, the CI Dockerfile, `README.md` and
  `docs/build.md` all move together — the MSRV job asserts they agree.
- **wasmtime 48 → 50, zip 2 → 9** (locked at 9.1.2). zip 9's `ZipFile::name()`
  returns a `Result<Cow<str>>`; `screen_recorder` now propagates that error instead
  of comparing the name directly.

### Security

- **The zstd 0.13 advisories are gone** (RUSTSEC-2026-0391/0398/0403). They came
  from wasmtime's `cache` feature, which syscity never configures — it pulls
  `wasmtime-internal-cache` → zstd 0.13, a line with no patched release. Building
  wasmtime with `default-features = false` and without `cache` leaves zstd 0.14
  (via zip 9.1.2) as the only copy.
- **The three zip `extract()` waivers (RUSTSEC-2026-0367/0368/0369) are removed**
  from `deny.toml`: zip 9 fixes them, and `deny.toml`'s `wasmtime@48.0.5`
  duplicate-tree skip now names `wasmtime@50.0.0`.

### Fixed

- **The x86_64 Linux CLI links, and starts on 22.04.** Moving the build to
  `ubuntu-22.04` exposed that the ONNX Runtime `vision` links against — pyke's
  prebuilt for `x86_64-unknown-linux-gnu` — is compiled against glibc ≥ 2.38
  headers. On 22.04 the link fails outright (`undefined symbol:
  __isoc23_strtoll`, `std::__cxx11::…::_M_replace_cold`); on 24.04 it links but
  produces a GLIBC_2.39-only binary. The release therefore builds the
  `linux-amd64` profile, which drops the ONNX-based OCR/UI detection on this one
  target. `--features vision` from source restores it on a 24.04+ host.
- **The cargo cache is keyed by runner image.** `Swatinem/rust-cache` keys on
  `Linux-x64`, so the 22.04 job could restore a `target/` produced on 24.04.
  (It was not this run's failure — the fix landed and a cold build failed the
  same way — but the two jobs should not be able to share compiled objects.)

## [0.3.14] - 2026-10-25

### Highlights

- **CI is hardened for a public repository.** Every workflow now declares `permissions: contents: read` (only the release job elevates, to `contents: write`); all 98 action references are pinned to commit SHAs rather than mutable tags; every job has a `timeout-minutes`; the expensive jobs need the lint job, so a formatting failure no longer spends an hour of macOS runner time; and a new push to a pull request cancels the run it supersedes.
- **macOS runner time cut.** macOS is 89% of this repository's metered usage — $714.61 of $801.90 for the 25 days in October's report, at ten times the Linux rate. The macOS test suite now runs on `main` only and the macOS arm of the `build` job is gone, so a pull request spends no macOS minutes at all. The release workflow is untouched.
- **`Eval Nightly` runs again.** It had failed every night, not on an eval but on the build before it: `cargo build --no-default-features --features plugins,sqlite-vec` did not compile.

### Added

- **`Windows Check`**: `cargo check --all-features` on `windows-latest`, i.e. the `x86_64-pc-windows-msvc` target the release pipeline ships. Before this, the only Windows coverage prior to a tag was the mingw cross-check, which cannot link and skips `ort` — 57 `cfg(target_os = "windows")` sites were unexercised on the target users run.

### Fixed

- **A fresh clone no longer fails suite validation on a suite nobody has
  generated.** `evals/suites/gaia_l1.yaml` is committed, but the task file it
  points at is generated per machine and gitignored (GAIA's terms forbid
  redistribution), so `tests/eval_suites_validate.rs` failed in CI on every
  commit since the GAIA wiring landed. A manifest now declares
  `generated_tasks: true` and validation skips it only when the absence is
  declared — an unparseable manifest still fails. Running the suite before the
  importer has run now names the importer instead of returning a bare ENOENT.
- **The Windows ffmpeg download compiles again.** zip 9's `ZipFile::name()`
  returns `Result<Cow<str>>`; the Unix path was updated but the
  `cfg(target_os = "windows")` path was not, and only the Windows job compiles
  it. `Windows Check` and `Windows Cross Check` both failed on it.
- **Tool-call markup no longer reaches the user as an answer.** When the
  tool-iteration budget is spent, the closing round runs without tools — exactly
  when a model is most likely to emit one more call as plain text. A provider
  that streams that attempt as template markup (deepseek-v4 through a relay)
  left `</｜｜DSML｜｜ calls>` as the reply; two GAIA trials answered with it.
  The guard that catches this on ordinary rounds did not cover the closing
  round, which has no round left to nudge. The markup is now stripped from that
  reply, so the answer is whatever prose surrounded it.
- **A provider outage is no longer recorded as a score.** Three consecutive tasks whose
  every trial failed without spending a token now abort the run with an explicit error and
  write no ledger row — no model answered, so there is nothing to measure. On 2026-10-27 an
  exhausted DeepSeek balance (HTTP 402) turned 148 of 159 GAIA trials into instant failures
  and the summary reported `7/159 = 4.4%` as if it were a capability number.
- **The crate compiles without `simplex` and `browser`.** `add_simplex_channel` referenced `crate::channels::simplex` without a feature gate (every other channel pairs a gated implementation with a `#[cfg(not(…))]` stub), and `InfraState`'s initializer set the `browser`-gated `export_pool` field unconditionally. That is what broke `Eval Nightly` nightly.
- **`MSRV Check` now checks something.** It ran `cargo check --all-features` on toolchain 1.95 — the same compiler every other job uses, since `rust-toolchain.toml`, `Cargo.toml` `rust-version` and the CI `toolchain:` input all say 1.95. It is now a consistency assertion between those three declarations, which is the property that silently breaks when a value drifts.

### Security

- **ctutils 0.4.5** clears RUSTSEC-2026-0385 (non-constant-time mask generation).
- **RUSTSEC-2026-0387** (crypto-bigint, secret-dependent branches) is waived. The patched line is 0.7.6, but `jsonwebtoken 11.1.0` — the latest release — still pins `elliptic-curve 0.13` / `p256 0.13`, which are built against crypto-bigint 0.5. The waiver follows the reasoning already recorded for RUSTSEC-2023-0071 on the same chain: the runtime path only verifies inbound bearer tokens against public keys, and the private-key side is a dev-dependency minting a token for a mock JWKS. Both files say when to revisit it.

### Changed

- **Work lands directly on `main`; `develop` is gone.** Actions minutes are free on a public repository, so the integration branch only parked unverified commits until a pull request opened. The one rule that matters is written down in `ci.yml`: no `v*` tag until the CI run for the commit it points at is green.

## [0.3.13] - 2026-10-22

### Highlights

- **The chat input works again.** Typing a single character into the composer threw `Maximum update depth exceeded. The result of getSnapshot should be cached to avoid an infinite loop.` and swallowed the keystrokes. The guard is assistant-ui's Tap store; the defect is `@assistant-ui/core@0.2.23`, which recomputed the thread-list state into a referentially unstable object while the list was unconnected, so every store read looked like a change (upstream assistant-ui/assistant-ui#6440). `@assistant-ui/react` moves to 0.15.30 and `@assistant-ui/react-markdown` to 0.14.23, the first release on that peer range. The 0.15 line retired `useComposerRuntime`, so the composer is reached through `useAui().composer`.

### Security

- **tokio 1.54.1** clears RUSTSEC-2026-0384, a race in `time::Interval` that arrived with 0.3.12's tokio 1.54.0 bump.
- **rustls-webpki 0.103.16** clears RUSTSEC-2026-0382 (certificate verification could accept distrusted intermediates); **webpki-roots** and **webpki-root-certs 1.0.10** clear RUSTSEC-2026-0381 and -0383 (bundled roots trusting distrusted emSign intermediates).
- **vite 6.4.5** clears three `launch-editor` advisories in the `web/` dev dependency.

## [0.3.12] - 2026-10-20

### Highlights

- **The dependency graph is current across the board.** The Rust side moved to sqlx 0.9, rand 0.10, `sha1`/`hmac`/`sha2` on the digest 0.11 stack, ed25519-dalek 3, notify 8, cpal 0.18, nix 0.31, toml 1.1, ort 2.0.0-rc.15 and pdf-extract 0.12 (lopdf 0.42); the frontend to TypeScript 7, React 19.3, Vite 8 in `site/` and vite-plugin-pwa 2. Two of those carry security fixes: **wasmtime 48.0.7** clears RUSTSEC-2026-0378 and RUSTSEC-2026-0379 — the latter a Cranelift aarch64 miscompile, CVSS 9.3 — and **pdf-extract 0.12** moves lopdf to 0.42, clearing GHSA-6fj4-rcr3-r7rr. rand 0.10 splits the OS entropy source into a fallible `SysRng`; the session-token, PKCE and gateway-token paths keep using the OS source, and session creation now reports a failure instead of panicking.
- **macOS release builds link again.** `cargo build --release` failed with an undefined `___isPlatformVersionAtLeast`: ort's prebuilt `libonnxruntime.a` carries Objective-C++ CoreML objects that call that clang compiler-rt helper, and rustc links with `-nodefaultlibs`. It only surfaced under the release profile's `lto = true` + `-dead_strip`, which walk the whole archive. `build.rs` now links compiler-rt on macOS when `vision` is enabled.
- **Two CI blind spots are closed.** A `Windows Cross Check` job compiles `x86_64-pc-windows-gnu` on every pull request — `tools/win_appcontainer.rs` previously had no PR-time coverage at all — and a `Release Link (macOS)` job performs a real release link on pushes, because every other job runs `cargo check`, which never links.

### Changed

- Pairing codes are drawn with `random_range` rather than `%` over a full-range value, removing the modulo bias.
- The stale `RUSTSEC-2026-0187` (lopdf) audit ignore is gone: pdf-extract 0.12 moved to lopdf 0.42, so the advisory no longer matches anything.

### Fixed

- cpal 0.18 and notify-debouncer-full 0.7 compile on Linux — `DeviceTrait::name` is the `Display` impl now, and the debouncer's recommended cache is `NoCache` there — and under clippy.
- The HMAC e2e helpers import `KeyInit`, which hmac 0.13 moved off `Mac`.

### Removed

- `rustyline`, declared since March but never referenced: interactive input moved to crossterm the same day it was added. Dropping it also removes `clipboard-win`, `error-code` and a duplicate `unicode-width`.

## [0.3.11] - 2026-10-18

### Removed

- **Office document export** — the `pptx`/`docx`/`xlsx` converters (`src/office/`) and the `?to=` download target are gone, along with the four crates that existed only for them (`docx-rs`, `rust_xlsxwriter`, `ppt-rs` and the test-only `calamine`). The dependency graph is the point: it carried **four copies of `zip`** and, through `ppt-rs` → `pdfrs`, a whole PDF-rendering subtree (`syntect`, `subsetter`, `ttf-parser`, `aes`, `cbc`) for one feature. It now carries **two** `zip` copies — the direct one, still used by the plugin installer and the RAG loader, and the updater's — and `ppt-rs`/`pdfrs` are gone. `write_report` still writes and previews markdown and HTML, and **HTML now downloads as PDF** (`?to=pdf`) rendered by a real browser: the gateway holds one `BrowserPool` for export, shared with the debugging bridge when it is enabled, and each export gets a fresh tab closed whether or not the render succeeds, with a 30-second ceiling. A browser is the honest engine here — the document is arbitrary agent-authored HTML, and a partial CSS renderer would not fail but produce a plausible-looking PDF with a broken layout. Without the `browser` feature the export answers 501; with it and no pool yet, 503.

### Added

- **`video_generate`**, as the fourth media kind — the gap the hermes comparison actually records ("完全没有视频"). It rides the same `generate_media` abstraction as image, speech and transcription, with the configured provider's credential. **Video is the first kind that is not one request**: the vendor accepts a job, reports progress and serves the result when it is done, so the submit → poll → fetch loop lives in the provider, with a five-second interval and a ten-minute deadline (a job that never finishes must not hold an agent turn open for ever). The paths are the OpenRouter-style contract (`POST /videos`, `GET /videos/{id}`, `GET /videos/{id}/content`), which is a real, already-configured syscity preset. `duration`, `aspect_ratio` and `resolution` travel as vendor hints, the way the image and speech knobs do. **Two limits stated rather than implied**: the path is not yet per-preset (a vendor whose media endpoint sits elsewhere needs that field before it works), and `video_analyze` is deliberately absent — watching a video is a *vision* capability, not a generation one, and folding it in here would put two unrelated things behind one request type. The tool waits synchronously, so a turn that generates a video blocks for as long as the job takes.
- **A media capability on the provider layer** — the vocabulary, not yet the implementations. `image_generate`, `tts` and `stt` each grew their own path: a hardcoded `https://api.openai.com/...` endpoint and their own read of `OPENAI_API_KEY`, which means media work ignores the configured provider, its credential and its fallback chain. `src/providers/media.rs` now defines the kinds (`Image`, `Speech`, `Transcription`, `Video`), one request shape, and the three ways a vendor actually answers — inline bytes, a URL, or text — because modelling those as one `Vec<u8>` would make every caller guess. `Provider::generate_media` is **defaulted to a refusal in words** ("this provider does not support speech generation"): most providers do not do media, and that is a better answer than a missing method or an opaque failure. The OpenAI provider now implements image, speech and transcription on it, through the same gateway client chat uses — so media gets the configured credential, retry, timeout and rate limiting instead of a second read of `OPENAI_API_KEY`. Speech reads bytes from `post_json_streaming`, which already existed; no new client method was needed. Transcription now goes through the same path too, via a **multipart** method on the gateway client whose parts are described rather than built — the retry loop takes `Fn`, so a one-shot form could not be replayed, and the form is rebuilt from owned bytes on every attempt. **The three tools now go through it.** `image_generate`, `tts` and `stt` no longer create their own `reqwest::Client`, post to a hardcoded `https://api.openai.com/...`, or read `OPENAI_API_KEY` / `DALL·E_API_KEY` at all: they take the configured provider from the tool context and call `generate_media`, so media uses the same credential, retry, timeout and rate limiting as chat. **Two limits stated plainly:** it uses the *active* provider, not the router's fallback chain, and only the OpenAI provider implements media so far — so a deployment whose chat provider is, say, Gemini now gets "gemini does not support image generation" where it previously worked by reading `OPENAI_API_KEY` regardless of the configured provider. That is the honest consequence of making media follow the configuration: the old behaviour was a second, unconfigured path to one vendor. The vendor-specific knobs the tools already exposed — image `size`/`style`, speech `voice`/`speed`, transcription `language`/`temperature`/prompt — travel as documented vendor hints rather than being silently dropped. `stt`'s `response_format` argument is gone: the abstraction always returns text, so the parameter no longer selected anything. With no provider on the context a tool says so instead of falling back to an environment variable, and `tts` still falls back to the local `say`/`espeak` binary, which is not a vendor. **The three tools are not re-plumbed yet**; until they are, they still reach OpenAI directly.
- **Named execution backends, reachable from the `shell` tool.** A deployment declares them under `[security.execution_backends.<name>]` — `type = "docker"` with an `image`, or `type = "ssh"` with a `host` — and the agent asks for one **by name**, never by image or host, so what is reachable is the deployment's decision and a call only chooses among those. The name travels to the tool through the same per-call context the fence posture uses. **A name that is not configured is an error, not a quiet fallback to local**: a command that meant to run elsewhere and ran here instead would have answered a different question, and the message names what *is* available so the next call can be right. A backend that cannot honour the fence (ssh) fails the call with its reason. The same argument and the same rule are on `shell`, `process` and `code_exec`, so the three cannot disagree about what a missing backend means. **A broken backend now says what is broken**: a missing client program is reported as the backend being unusable ("the `docker` backend cannot run: the `docker` command was not found — is it installed and on PATH?") rather than as the local runner failing to spawn a program the caller never named, while a permission error keeps its own meaning; and a container is refused a working directory the fence did not grant, since it can only see what was mounted — the alternative is docker answering "no such file or directory", which reads like a typo. The `ssh` options are built in one place shared with `computer::remote_control`, pinned by a test, so the two clients cannot drift.
- **Remote execution: a `docker` and an `ssh` backend behind the existing `ProcessRunner` seam** (`src/tools/process_runner/remote.rs`). A request can now name where it should run — `ExecutionBackend`, defaulting to `Local`, so nothing that does not ask changes — and selection is per request rather than a property of the process. **The two backends answer the write-fence question differently, and that difference is the whole design.** *Docker translates it*: granted roots become read-write bind mounts, `deny_network` becomes `--network none`, and the `.git`/`.syscity` carve-outs become read-only mounts emitted after the roots that contain them, because a nested mount is what shadows an outer one. The host filesystem outside those mounts is not read-only but absent, which is stronger than the local fence can say — and an absent carve-out is shadowed with an empty read-only tmpfs, so a `.git` that does not exist yet still cannot be created. That last case is one Linux's own posture does not cover, since Landlock cannot subtract a subtree. *SSH refuses it*: there is no far-side kernel a fence could be applied to, so a fenced request is rejected with the reason and told to run locally or on docker — never run unfenced, because quietly dropping the fence would turn the one guarantee this project is built around into a suggestion. An unfenced request runs with every argument quoted, since the command is reassembled into one string and parsed again by the remote shell. **What a remote backend cannot do is documented rather than left to be discovered**: the seccomp escape-vector deny list, `pre_exec` rlimits (an opaque closure, so there is nothing a container flag could be built from — dropped with a warning rather than refused, because the shell tool sets one unconditionally), process-group kill at timeout, and the escalation path keyed on the local fence's stderr.
- **SimpleX Chat**, as a channel — the fourth with no webhook route, and the one that is a client of a *local daemon* rather than of the platform: the gateway holds a WebSocket to `simplex-chat`, and what travels on it is **SimpleX's own command language wrapped in JSON** (`{"corrId": …, "cmd": "/_send @<id> json […]"}`), with the message JSON-encoded inside the command string. Addressing is always by id — the display-name forms resolve at the daemon and silently drop when they do not, which is not something a reply should be able to do. **Contact requests are accepted automatically**, since otherwise nobody could ever reach the bot; that is not the access control, which runs on every message afterwards. **SimpleX has no mention** — in a group a sender cannot address the bot, so group messages arrive marked unmentioned, which makes `require_mention` mean "say nothing in groups" (off by default, so a group the bot is in works). Only text is routed; images, files and voice notes are separate events carrying no text and are skipped, as are the file-transfer offers, which are not fetched. The daemon is application-silent for long stretches, so idle time is not mistaken for a dead socket — the keepalive is the WebSocket's own ping. Configure with `SIMPLEX_WS_URL` (default `ws://127.0.0.1:5225`), then `syscity channels add simplex`.
- **IRC**, as a channel — the third with no webhook route and the first that is not a WebSocket: IRC is a plain line protocol over a TCP socket, spoken directly. TLS is on by default on port 6697. **In a channel the bot answers when it is named** (`nick:`, `nick,` or `nick `), and the name is removed before the agent sees the text; a message that does not name it is still delivered but marked unmentioned, so `require_mention` decides rather than the channel — and this is the one channel whose default for that setting is `true`, because a bot sitting in a channel answering everything said in it is the wrong default. A private message is answered to its sender. **The nickname asked for is not always the one handed back** — a server that already has it returns `nick_`, then `nick_1` — and it is the confirmed name that a channel message must be addressed to, so that is what the bot watches for. **The message limit is bytes, not characters**: IRC caps a whole line at 510 bytes including the command that carries it, so a long channel name leaves less room, and replies are split on that budget at character boundaries. A reply is itself a protocol line, so newlines and NULs are neutralised before sending — otherwise an agent's answer could carry a second IRC command — and incoming colour codes are stripped. Configure with `IRC_SERVER`, `IRC_CHANNEL` and `IRC_NICKNAME` (plus `IRC_NICKSERV_PASSWORD` for a registered nickname), then `syscity channels add irc`.
- **DingTalk (钉钉)**, as a channel, over **Stream Mode** — the second one with no webhook route, and its own shape again. Stream Mode opens no socket until an HTTP call hands one over: the gateway asks for a connection, gets an endpoint and a one-shot ticket, and only then connects — so a reconnect starts with that handshake rather than with the socket. **Every delivery has to be acknowledged**, before it becomes a turn and on the same connection, because an unacknowledged message is redelivered; a redelivery is acknowledged again without becoming a second turn. And **a reply does not go back over that socket at all** — it is an HTTP POST to a `sessionWebhook` URL that arrives inside the message, which means the sender influences a URL the gateway then sends a request to, so it is checked against DingTalk's own hosts before anything is sent. That URL expires, which is the platform's own limit rather than this channel's: a bot can only answer a conversation it has heard from recently, and a reply after the window closes is refused with that reason. A group message's mention comes from the platform's own field rather than being scraped out of the text, so `require_mention` works here. Only text messages are routed, and replies over 20,000 characters go out as consecutive messages. Configure with `DINGTALK_CLIENT_ID` and `DINGTALK_CLIENT_SECRET` — with the app's robot set to Stream Mode — then `syscity channels add dingtalk`.
- **WeCom (企业微信)**, as a channel — and the first one with **no webhook route at all**. The gateway dials out to WeCom's AI Bot gateway and holds a WebSocket open; the same socket carries messages both ways, so there is nothing to expose publicly and nothing to point at the gateway. Inbound still goes through the tail every other direct-message channel uses, so access control, `/new` and the session mapping that reply addressing depends on are shared rather than reimplemented — which is also why that tail grew a mention state: a group message is exactly one that is not a direct message, and the inbound stage reads that to decide whether an unmentioned group message should be suppressed. Without it a WeCom group's bot would answer every message in it. **A reply is a frame that echoes the message it answers**: every inbound message carries a `req_id` and answering means sending it back, which is what puts the answer in the right thread. That window closes, so the last `req_id` per chat is remembered and an expired one falls back to starting a message instead — a fallback a **group does not have**, because an AI Bot cannot start a conversation in a group, so such a reply is refused with that reason rather than sent into the void. The same rule means the channel can only answer a conversation it has heard from. The platform allows one connection per bot and a reconnect is a fresh authentication rather than a resumption, so the channel reconnects on a 2/5/10/30/60-second backoff and re-subscribes; if another connection takes the bot's place it stands down rather than fighting for the socket. Only text messages are routed — images, files and voice notes arrive over the same socket and are acknowledged and skipped — replies over 4000 characters go out as consecutive messages, and there is no typing indicator, because the bubble on this platform is the first frame of a *streamed* reply and this channel does not stream. Configure with `WECOM_BOT_ID` and `WECOM_SECRET`, then `syscity channels add wecom`.
- **Microsoft Teams**, as a channel: a Bot Framework activity in, the Bot Framework connector out. It is the second bearer-token channel, and it needs a check Google Chat's does not. The token has to verify against the issuer's published keys **and** name your app as its audience — that is what says Microsoft minted it for this bot — and then its `serviceurl` claim — one word, lower case, which is the name both Bot Framework SDKs look up and the one the token actually carries — has to match the activity's, which is what says it was minted for *this* conversation surface. A token Microsoft legitimately signed for another tenant's connector passes the first check and fails the second, which is why both are there. The reply address is two values rather than one: a reply goes to `{serviceUrl}v3/conversations/{conversationId}/activities`, and the service URL is per-tenant (the regions differ by path — `/amer/`, `/emea/`, `/apac/`), so the pair travels joined in the conversation id. The service URL is held to an allowlist of Bot Framework hosts before a freshly minted token is attached to it, because that host is what decides where this bot's credentials go. Conversation updates, reactions, invokes and typing all arrive on the same URL and the bot's own activity would loop if it were answered, so only messages from people become turns; Teams' `<at>…</at>` mention markup is removed but the name inside it is kept, so a mention of a colleague does not lose their name on the way to the agent. Replies past 28,000 characters go out as consecutive messages, and the outbound half is configured separately from the inbound one, so a missing app secret warns without taking the verification down with it. Configure with `TEAMS_APP_ID`, `TEAMS_TENANT_ID` and `TEAMS_CLIENT_SECRET` (`TEAMS_ISSUER`/`TEAMS_JWKS_URL` default to the public cloud), then `syscity channels add teams`.
- **Google Chat**, as a channel — the first whose webhook is authenticated by a **bearer token** rather than a signature, which is why it arrives with a shared verifier (`gateway::jwt_verify`) and an outbound OAuth token source (`channels::oauth_token`) rather than a signature helper of its own. The token is verified against the issuer's published keys and **then its identity is checked**: Google signs these for its own service accounts, so a valid signature proves Google issued the token, not that it was issued for *this* app — the `email` claim is held to a configured allowlist, and an empty list refuses everything. `issuer`, `audience` and `jwks_url` are required rather than defaulted, because they depend on the app's **Authentication Audience** setting and a wrong guess would reject every delivery. Only user messages are routed: a bot's own reply arrives through the same webhook and answering it would make the bot talk to itself, and Chat's non-message events are acknowledged and skipped. Replies past 4096 characters go out as consecutive messages. The outbound half is configured separately from the inbound half — they use different credentials — and a missing service account warns without taking the inbound check down with it.
- **Twilio SMS**, as a channel: a form-encoded webhook in, the Messages API out. Its signature differs from every other channel's in one way that shapes the whole config: `X-Twilio-Signature` is `base64(HMAC-SHA1(auth_token, url + Σ key+value))` over **the URL Twilio dialled** plus the parameters in key order — and that URL cannot be read back off the request, because behind a tunnel or a proxy the gateway sees `127.0.0.1:<port>` while Twilio signed `https://…`. So `TWILIO_WEBHOOK_URL` is required configuration rather than a convenience, and a delivery that cannot be checked is refused: there is deliberately no "skip validation" switch, because a channel whose authentication can be turned off is not authenticated. Both spellings of the scheme's default port verify, since Twilio has signed with and without it. Replies past 1600 characters go out as consecutive texts split on a word boundary — SMS has no editing, threading or reply-to, so that is the closest thing to one reply the medium has — and Twilio's status callbacks, which arrive on the same URL carrying no body, are acknowledged without becoming an empty turn. Configure with `TWILIO_ACCOUNT_SID`, `TWILIO_AUTH_TOKEN`, `TWILIO_FROM_NUMBER` and `TWILIO_WEBHOOK_URL`, then `syscity channels add twilio`.
- **LINE**, as a channel: a signed webhook in, the Messaging API out. The signature is `base64(HMAC-SHA256(channel_secret, raw_body))` in `X-Line-Signature`, computed over the bytes *as sent* — so the body is verified before it is parsed, since re-serialising the JSON would change the whitespace the signature covers and the check would stop matching. Inbound and outbound use **different** credentials (the channel secret verifies what LINE sends us, the channel access token authorises what we send to LINE), which is why they are two config fields rather than one `token`. Replies go out through `message/push` rather than `message/reply`: a reply token is valid only for the delivery that carried it and expires within a minute, which an agent turn routinely outlives. Only text messages are routed — LINE reports follows, joins, leaves and postbacks through the same endpoint, and those are acknowledged and skipped. Markdown is stripped rather than sent literally, because the text message type renders none of it. Configure with `LINE_CHANNEL_ACCESS_TOKEN` and `LINE_CHANNEL_SECRET`, then `syscity channels add line`.
- **`/handoff [take <file>]`**, over `sessions.handoff` and `sessions.handoff_take`: carry a session to another gateway. There is no transport between gateways, so a handoff is a file — the conversation plus the session state that is not in the messages (its name, its model, and the plan it was working through) — which the other gateway applies to a session of its own. Nothing about the sending session changes. The bundle is versioned, and a version this build does not read is refused rather than partly applied. Two limits are stated rather than implied: the plan travels but is not applied, because a plan is the receiving agent's own bookkeeping (it builds one from the conversation), and the file is confined to the transcripts directory, since a caller-supplied path that could name any file would make this "read whatever the gateway can".
- **`/snapshot` and `/rollback`**: a session-scoped checkpoint of the *files* its writes replace, and the way back to it. The content a write destroys cannot be reconstructed afterwards, so the pre-image is kept **before** the write — which means a hook on the three tools that name the file they are about to overwrite (`file_write`, `file_edit`, `apply_patch`) rather than anything reading the audit log afterwards. Nothing is recorded until `/snapshot` opens a checkpoint, so the feature costs nothing until it is asked for; a rollback restores those files, removes the ones the writes created, and drops that checkpoint and every newer one, since they describe a state that no longer applies. Recording survives a restart (a checkpoint left open stays open), because a rollback that silently covered only part of a session's writes would be worse than none. `shell` is deliberately not covered: it can overwrite any file without naming one, and a checkpoint that guessed would be worse than one that says what it covers. The conversation is untouched by a rollback — `/undo` is what walks that back.
- **`/branch [name]`**, over a new `sessions.branch` method: continue this conversation down a second path without disturbing the first. The branch is a new session holding what this one has so far — copied by the agent, which owns the turns and the message window, and written to the session store as it goes, so it is a conversation like any other: it appears in the session list, `chat.history` shows it, and `/resume` switches to it. The copy carries the turns and the context and deliberately not the redo stack, which is a fact about the parent's history rather than about the conversation. A copy that fails takes its session row with it, so a failed branch does not leave an empty session that looks like a branch.
- **`/queue` queues prompts for the next turn**, with `list`, `rm N`, `edit N <text>`, `move A B` and `clear` to change your mind before it runs. The name was already taken by the *mode* (what an arriving message does to a running turn — steer, interrupt, follow-up), and that moved to `/queue mode`; the bare `/queue interrupt` spelling still sets it, so an existing habit does not start queuing the word. Routing follows hermes': a leading management verb whose arguments fit manages the queue, anything else is a prompt, and `/queue add <prompt>` forces the other reading. A released prompt goes back through the inbound pipeline rather than straight to the agent, so it is routed, written to the history and answered to the channel it came from — and it runs when the turn it was queued behind finishes, which is what makes the queue a queue rather than a second way to interrupt.
- **`/import <file>`** in the TUI, over a new `sessions.import` method: the other half of `/save`, and narrower on purpose — only the JSON rendering round-trips, because Markdown, HTML and text are documents written for a person and re-reading a conversation out of one would be guesswork. The messages are appended to the session's history, where the next turn and the history view find them. The file is resolved inside the transcripts directory and nowhere else: a caller-supplied name that could name any file would make this "read whatever the gateway can read".
- **`/save [md|html|json|text]`** in the TUI, over a new `sessions.export` method — and `/export-session` takes the same format argument. The two export paths disagreed: the command wrote HTML and nothing else, from the transcript buffer this process happened to hold, so a session untouched since the last start could not be exported at all and the formats one path offered the other did not. Both now read the **session store**, which is the durable record, and render through one writer (`gateway::session_export`); `/export-session` with no argument still writes HTML, which is what it always did. `/save` prints the path it wrote.
- **`/plan`** in the TUI, over a new `sessions.plan` method: the goal, each step of the agent's plan marked done / current / pending with the current step's expected outcome, and a count. The plan is the agent's own (built by the planner, advanced by the `update_plan` tool), so the method asks the agent rather than tracking anything separately; a conversation with no plan answers "none", which is its ordinary state rather than an error.
- **`/undo [n]`** in the TUI, and the `sessions.undo` method behind it: the conversation's last turn — or `n` of them — is dropped from the agent's context and its turn log. The machinery was already there and merely unreachable (`Thread::undo_last_turn` with its redo stack and SQLite cleanup, and an `AgentQuery::UndoLastTurn` that nothing sent); what is new is a way in, and a loop that stops when there is nothing left rather than asking for turns that do not exist. The count reported is the agent's answer, not the one asked for. `/title` is `/rename` under the name hermes uses.
- **The OAuth device flow (RFC 8628)**, for logging a provider in with no browser on the gateway's host — over SSH, in a container, on a headless box. A provider config gains an optional `device_auth_url`; `providers.auth_start` then takes `mode: "device"` (and the CLI, `syscity provider auth <id> --device`) and answers with a code to type at the provider's verification URI instead of a redirect. There is no callback to complete it: `providers.auth_status` polls the provider on each call, so the client that is waiting is what advances the login, and the answer carries the code, the interval the provider asked for, and the reason for a refusal. A provider configured with `device_auth_url` and no `auth_url` is device-only and is started in device mode without being asked; `auth_url` is now optional to allow exactly that.
- **The preset list is seven,** down from a high of 35: `openai`, `anthropic`, `deepseek`, `kimi`, `ollama`, `qwen` and `openrouter`. A preset buys convenience, not capability — any OpenAI-compatible endpoint was always reachable through `base_url` — and each of the other twenty-eight was one more fact (base URL, model ids, auth shape) that could rot without anyone noticing. Nothing was deleted from the code: `gemini`, `azure` and the rest are still protocols a custom provider can name, and adding a vendor back is one TOML table plus a resolver test. The alternative entry, kept below, records the breadth pass that this narrows.
- **Twenty more built-in providers**, taking the registry from 15 to 35: the aggregators and gateways `openrouter`, `ai-gateway` (Vercel), `huggingface`, `opencode` (Zen) and `kilocode`; the inference platforms `nvidia`, `fireworks`, `novita`, `gmi`, `nebius`, `deepinfra`, `arcee` and `upstage`; the vendor endpoints `groq`, `zai` (Z.AI's international GLM), `stepfun`, `xiaomi`, `tencent-tokenhub`; and the local pair `ollama-cloud` and `lmstudio`. Each is one table in `presets.toml` — display name, suggested models, and the endpoint's protocol, base URL, auth and context window — so it appears in `syscity setup`, in the WebUI's provider picker and in `models.presets` without any code naming it. Providers whose model ids carry a vendor prefix (OpenRouter, the Vercel gateway, Hugging Face) are listed by the gateway's own spelling.
- **`--profile <name>`** (and `SYSCITY_PROFILE`) runs against an isolated home under `<base>/profiles/<name>` — its own config, database, skills, memories, sessions and secrets. A profile is a path root, and a path root is a process: two profiles never share a process, a database or a cache, which is what makes them isolation rather than a namespace. `syscity profile list|create|path` manages them, and a name that is not one ordinary path segment is refused with the reason rather than sanitised.
- **`@path` completion in the TUI.** Typing `@` at a word boundary completes a path in the agent's workspace: the list shows one directory at a time, fuzzy-ranks the names, and accepting a directory inserts `@src/` so Tab keeps drilling while accepting a file closes the token with a space. Lists come from the gateway's existing `workspace.list` (the same call the WebUI file tree uses), fetched lazily — one request per directory actually entered, never one per keystroke — and completion itself stays a synchronous read of what is cached, so Tab never waits on the network and works offline (it simply offers nothing). A directory the gateway refuses is remembered as unavailable; the cache is dropped on a session switch or a lost connection.
- **Code blocks are syntax-highlighted in the TUI.** A fenced block is highlighted as a whole — one parse pass over the block, so a multi-line string or comment keeps its colour across the break — using the language tag off the opening fence (`rust`, `rs`, `py`, …), and rendered per line. The theme is built from the TUI's own palette rather than a stock colour scheme, so on a 16-colour terminal the highlighting stays inside the colours that terminal actually has instead of degrading into arbitrary collisions. Blocks are cached by `(language, body)`; a growing block is simply a new entry, so streaming does not re-highlight on every frame.

- **`[security] guardian`** (default `false`) has a second model review every tool call that reaches human approval. It is **deny-only**: a rejection refuses the call without asking anyone, a passing review adds the reviewer's reason to the approval a human sees, and an unavailable reviewer leaves the approval exactly as it was — the model can stop a call but never grant one in the human's place. `guardian_model` picks the reviewer; the default is the configured provider's own.
- **`[security] shell_safety` and `[security] sandbox_interceptor`** (both default `false`) install two policy hooks that were written but never plugged in. `shell_safety` classifies every segment of a shell command — a safe binary runs without prompting, a risky one asks, a dangerous one (`rm -rf /`, fork bombs) is refused; `shell_safety_unknown_binary = "ask" | "allow"` decides what an unrecognised binary means, since the built-in safe list is ~90 names and ordinary work runs plenty outside it. `sandbox_interceptor` applies a command/path blocklist and flags credential-shaped arguments for approval. Both are gateway-wide and read at startup. Off by default: turning either on changes which calls reach a human.
- **`[security] browser_allow_private`** (default `false`). The browser tool now runs the same SSRF guard `web_fetch` has always run, so private and loopback addresses need this switch to be reachable again — for a deployment driving its own dev server on `localhost`. The scheme rule is unaffected: `file:` stays refused either way.

### Changed

- **`syscity channel list` shows every channel.** It read a hand-written list that had drifted: WeChat MP was missing, so a channel the gateway was actually running could not appear in `channel list` at all, and the same pattern in `channel status --agent` was missing two more. The channel list, the compile-time feature table and the `Channels:` hint are now all derived from the channel enum, so a channel added later shows up without also being added to four places — and `channel add`/`stop`/`remove`/`test` read one mapping rather than seven copies of it.
- **One provider registry, and a preset is authoritative for its vendor.** Vendors were listed twice — once in `presets.toml`, once in a hand-rolled table in the model router that carried a second copy of the display names, base URLs and model lists — and the two disagreed, so a vendor could resolve while never appearing in a picker. The second table is now derived from the first: adding a provider is one entry, and a test holds the two in step. Alongside it, a provider's config key now names the vendor at runtime: a provider keyed `grok` gets the xAI preset's context window and stream family rather than whichever preset its `provider_type` spelling pointed at, and `provider_type` keeps its other job — choosing which endpoint of a dual-protocol vendor to use, like Kimi's `/v1` or its `/anthropic`. Also: the Ollama preset handed out `http://localhost:11434` as a base URL while the resolver appends `/chat/completions`, so the `/v1` path the preset itself uses is what it now gives out; `models.presets` returns its vendors sorted rather than in hash order, so the picker's buttons stop moving between opens; and a preset's first suggested model is now its default model, where the two used to disagree.
- **The main turn loop compacts context before asking, not after failing.** Compaction was proactive only on the non-streaming path; the loop that runs ordinary turns waited for a provider to reject the request for length. It now consults the same budget test, and records one decision per turn carrying both the token figures and the cost guard's, so the two budget levers read in one place.
- **The browser tool refuses private, loopback and non-web navigation targets.** Every `Navigate` now goes through the SSRF guard before Chrome is pointed anywhere: private ranges (literal and DNS-resolved) and the default `localhost` blocklist are refused, and so is `file://`, which used to open — handing a local file's contents to the page and to whatever the model can read back. Set `[security] browser_allow_private = true` to re-open private targets. What this does *not* cover: link clicks, form submits, `window.location`, meta-refresh, `window.open`, new tabs, `Back`/`Forward`/`Reload` and page subresources — closing those needs a CDP-level navigation subscription, not a check on the URL an action names.

## [0.3.10] - 2026-10-02

### Highlights

- **Channel replies reach the channel.** A message that arrived over Telegram, Slack, WhatsApp, Discord or any other channel was processed end to end — pipeline, agent turn, history, `AgentResponse` — and then stopped: nothing bridged that event into the reply dispatcher, so the answer never left the gateway. Every configured channel user got silence. The inbound dispatch path now runs the final answer through the outbound pipeline like the queue path does, and cron's `Announce` delivery — which had the same shape of hole — now dispatches to the channel it names instead of only emitting an event.
- **Authentication was two switches, and only one of them was enforced.** `auth_mode = "token"` gated WebSocket upgrades but left the REST surface open, because the REST middleware keyed solely off `security.auth_required` (default false). That surface includes `/v1/chat/completions` — the operator's provider key — and `POST /api/v1/ws-ticket`, whose ticket clears the WebSocket gate: an unauthenticated caller could mint one and connect. A configured auth mode now requires credentials on both transports, and the preferred ticket flow works end to end (the handshake used to re-derive identity from the `connect` frame alone, discarding what the upgrade had already validated, so ticket-authenticated clients landed with zero scopes).
- **MCP tools describe themselves.** A server's `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`) now drive a tool's capability: read-only tools stop prompting for approval and stay visible in plan mode, destructive ones keep it. Servers that publish nothing keep the conservative default, and tools whose names carry destructive verbs are classified when annotations are absent. Alongside: `[permissions]` rules can target MCP tools by name (`ask = ["mcp__gmail__send*"]`), and the Gmail preset — which pointed at a package that does not exist on npm — now names one that does.

### Added

- **`device_open_url`**: hand a `tel:`, `mailto:`, `sms:`, `https:` or `http:` URL to the operating system on mobile — the dialer opens pre-filled, the mail composer opens with the recipient, and the user confirms in the target app. Schemes are allowlisted in Rust and again natively.
- MCP tool capabilities are derived from the server's own annotations, with a name-based fallback for servers that publish none.
- `[permissions]` bare-name glob rules reach tools with no primary invocation argument, which is what MCP tools are: `ask = ["mcp__gmail__send*"]` now works.
- The desktop window title is "Syscity Desktop"; mobile keeps "Syscity".

### Changed

- **MSRV is 1.95** (from 1.94), pinned by `rust-toolchain.toml` as well as `rust-version`, and every CI job follows.
- Every WS refusal for a missing or unusable parameter answers `INVALID_PARAMS` — handlers previously read a missing `id` as `""` and reported `NOT_FOUND`, indistinguishable from a resource that does not exist.
- An approval-gated tool in a context with nobody to ask (cron, heartbeat, standing orders, goal runs, delegated sub-agents) now fails closed with a deny naming the `[permissions].allow` pre-approval path, instead of running silently on one path and hanging five minutes on another.
- A policy hook that matched a call and allowed it is authoritative; a hook configured for other tools no longer disables the approval fallback for every MCP and high-risk tool.
- Tests: the e2e tree gains journey coverage for the HTTP surface (probes, OpenAI-compatible endpoints, the ticket exchange, signed webhooks), approval and permission rules, MCP tools, hooks `ask`, channel round trips, heartbeat and standing orders, the admin WS method surface, plus integration coverage for the model router, RAG ingestion, the planner DAG, office conversion, attachments and the eval harness.

### Fixed

- **wasmtime 46 → 48.0.3** (RUSTSEC-2026-0314, a guest-triggerable host panic reachable from the `code_exec` wasm path, and RUSTSEC-2026-0316). The old version has no backport except an LTS line three majors back, which is why the MSRV moved.
- **A signal could abort the daemon on macOS.** wasmtime's default signal-based traps install a Mach exception port whose handler calls `libc::abort()` when a receive is interrupted — and any stray `SIGCHLD` from a child spawn can interrupt it. Signal-based traps are off for both the plugin runtime and `code_exec`.
- **A memory the agent observed was invisible to every conversation.** Recall is conversation-scoped, and all three memory stores filtered with strict equality, so an unbound (user-level) memory — which is what `observe` stores — was excluded by `NULL != ?`. The manager's own observe → session-context loop could not close.
- A reply reaching the channel is the assistant's answer, not an echo of the prompt — pinned by test.

## [0.3.9] - 2026-09-28

Released without a changelog entry (auto-generated notes). Its changes, from
the commits between v0.3.8 and its tag: TUI welcome banner; a chat re-login
card for an expired Syscity Cloud session; the cloud token clear gated behind
the `cloud` feature; permission rules judging each command-chain segment; a
network-allowlist policy proxy for fenced children; language-aware markers in
the fallback secret scanner; the process runner split into a module directory.

## [0.3.8] - 2026-09-23

### Highlights

- **A permission rules engine in front of every tool call.** A `[permissions]` config block carries the gateway-wide mode (`default` / `accept_edits` / `plan` / `bypass`), an `allow_bypass` switch (bypass is refused without it), and `allow` / `deny` / `ask` rule lists — each `"tool"` or `"tool:glob"` matched against the call's primary argument (shell → command, file tools → path, `web_fetch` → URL), evaluated in a locked order: deny → ask → allow → mode → hooks. A session can override its mode (`sessions.set_mode`, ephemeral until restart), the TUI gets `/mode` plus a status-line mode tag, and approvals offer approve / approve-and-remember (the invocation or its parent directory becomes a persistent allow rule) / deny. Plan mode hides and refuses every tool that has not declared itself read-only.
- **The Linux fence grows two layers and the macOS one grows an escape hatch.** A fenced command may ask to run outside its fence — declared up front via a reserved `permissions` block on the call, or failure-driven when the output says the fence refused it — with a human approving before the unfenced re-run, which is announced in the result. On Linux, the Landlock write fence is now stacked with a **seccomp escape-vector deny list** installed on every fenced run (`ptrace`, `process_vm_*`, `bpf`, keyring, module, mount and namespace syscalls are refused; a `clone` carrying any `CLONE_NEW*` flag is refused; `clone3` is forced back to a filterable `clone`), and an optional **namespace view** (`[security] fence_namespaces`, default `auto`): a user namespace plus a private mount namespace with a read-only root and a private `/tmp`, the working trees and `/dev`/`/run`/`/proc` re-bound read-write on top so `2>/dev/null` and AF_UNIX IPC keep working. The network posture (`[security] fence_network`) is a three-platform clause: Seatbelt `(deny network*)`, a Linux seccomp socket filter that leaves `AF_UNIX` alone, and withheld Windows capability SIDs. The `.git` and `.syscity` directories are unwritable inside any granted root on macOS.
- **Delegation is visible while it runs.** Task rows carry `parent_session` and `usage_tokens`; the gateway pushes `agent.usage` and `delegation.updated`; the TUI renders live delegation task rows, a run token counter, and an `/agents` view.

### Added

- The gateway publishes the WS method table and the dispatcher is held to it — every registered method must be in the table and every table entry must dispatch.
- TUI: `/theme` switches the palette and persists it in config; the palette is a `Theme` struct ported to Claude Code's dark theme; the terminal's background is detected via OSC 11 and the palette degrades to the terminal's color depth.
- TUI markdown rendering: inline code spans, consecutive pipe rows aligned as tables, block quotes with a dim gutter, OSC 8 hyperlinks for URLs in scrollback, list items with an accented marker, and ATX headings rendered as bold titles without the marker.
- TUI: multi-line paste inserts content one character at a time (no bracketed-paste surprises), `OSC 52` copies the last answer to the clipboard, `/retry` resends the last prompt through the send gate, and `/expand` reprints the last tool call in full.
- `read_only` is a declared tool capability, and `SandboxedTool` stops masking the capabilities of the tool it wraps.

### Changed

- Multi-user RBAC scaffolding that nothing wired up is removed; `requires_approval` now gates a call where there is someone to ask.
- The TUI event loop is a module directory rather than one file.
- The app version is 0.3.8 across the workspace, the desktop crate, and the web client.

### Fixed

- A reply that was only markup (no text after formatting) no longer completes the turn early.
- Browser: pages are reused across tool calls instead of pooled and abandoned; the empty-object argument shape the schema advertises is accepted; keys reach the page in a form the browser recognizes.
- The planner database URL had a space in it.
- The CORS example in the config guide taught a pairing the gateway refuses; the permissions system is documented in the tools module doc.

## [0.3.7] - 2026-09-20

### Highlights

- **The TUI runs inline.** `syscity tui` writes the conversation into the terminal's own scrollback as it arrives and redraws only a small live region at the bottom — composer, status row, blocking prompts. Native scrolling, text selection and copy keep working, and the transcript outlives the client. It is also no longer a one-line-at-a-time thing: output streams and freezes line by line, tool calls and results appear as they happen, approvals and `ask_user` questions take over the bottom of the screen rather than the whole of it, a message typed mid-turn is queued instead of run alongside, and a dropped socket is reconciled against the gateway's history on reconnect.
- **Browser control can actually interact.** Key combinations, right/middle/double/triple clicks, and drags that move; a screenshot now states the coordinate space it is in and refuses clicks outside it; `escalate` is an explicit way to say the page is not enough.
- **A pass over every trust boundary.** The gateway trades a long-lived token for a single-use, 30-second upgrade ticket and keeps credentials out of its own log lines; every event carries an audience so one client is not handed another's traffic; scopes are granted from the credential rather than from the request; webhook deliveries are bounded and replayed signatures refused; CORS no longer mirrors the request origin, and a wildcard origin can no longer be paired with credentials — **an existing config that has both will refuse to start** (see the note under Changed for the one-line fix).

### Added

- The TUI's status row doubles as a run indicator: an animated frame, a rotating word, and a parenthetical that carries the real information — elapsed time and whether the turn is thinking, responding, or inside a named tool call. It all goes away when the turn ends.
- `/history [n]` reprints a window of the conversation in reading order, and `/history more` pages backwards from the oldest message shown using the gateway's `before` cursor — so a session longer than the 100 messages a resume loads is now walkable back to its beginning.
- The composer lists the matching slash commands while a `/command` is being typed, windowed around the current `Tab` selection.
- `syscity tui` can run against a piped stdin/stdout as a line protocol: one line in, one turn out, slash commands included. Prompts that need a human are settled rather than left to time out.
- `feat(browser)`: key combinations with the macOS command that makes them deliverable; right, middle, double and triple clicks; drags that move the pointer.
- `feat(android)`: a stable code on a failed UI dump, an explicit check for whether the screen shows what was expected, and an observation that still hands over the screenshot when the UI tree could not be read.
- `feat(tools)`: `requires_approval` now gates a call where there is someone to ask; tools declare whether they can be safely retried; tools that drive one shared target are serialized against each other.
- `feat(skills)`: `/learn` authors a skill from a source or from this session, and writes where the watcher is already looking.
- A `...` menu on agent rows in the sidebar — rename, delete, settings.
- Observed token estimates are recorded beside the provider's own count, so the two can be compared.

### Changed

- **Breaking for existing configs: a CORS wildcard may no longer be paired with `allow_credentials`.** The gateway now refuses to start on `security.cors.allowed_origins = ["*"]` together with `security.cors.allow_credentials = true` — the pair tells every browser that any site may make credentialed requests. A config that has both will fail to start with an error naming the setting; set `allow_credentials = false` (nothing here needs it: cookies are not a credential, and the flag only decides whether a browser may attach the ones it holds), or list the origins you trust in `allowed_origins`. The config block in `docs/security-config.md` showed the pair and has been corrected.
- One place decides which model a fresh install uses, instead of the default being restated wherever it was needed.
- Authentication no longer treats cookies as a credential.
- The TUI's tool output is one transcript line per row and is capped by a row budget: the ellipsis is the last row of the budget, not an extra one. Live previews get five argument rows (leaving room for the `⚙ tool` header in a six-row region); a reprint from history gets eight.
- The web client refuses a connection rather than putting the gateway token in the URL when the ticket exchange fails for a reason other than the gateway not having one.

### Fixed

- The TUI padded every wide character in scrollback with a blank column, which made Chinese text look sparse and made lines wrap sooner than they should.
- The composer wrapped its input to the full width while the first row also carried the `> ` prompt, so an input that filled the row exactly lost its last character and the cursor clamped onto the one before it.
- A control chord that was not bound typed its bare letter — `Ctrl+U` put a `u` in the draft. `Ctrl+Alt` is still typed, because that is AltGr on several layouts.
- A multi-line tool call or result was packed into a single transcript line; the renderer drops a newline, so it came out as one run-together row, on screen and in scrollback.
- In line mode, a streamed answer was printed twice, and the line read from stdin was never the line sent.
- A slash command that failed ended the whole TUI; it is now a line of output.
- An approval the gateway refused was dropped from the queue, leaving the blocked turn with no way to be unblocked.
- The run state did not converge when the connection dropped: the status row could spin "running" forever and a prompt could keep the keyboard. In-flight requests now fail as soon as the socket dies rather than after their own timeout.
- Events were applied without checking which session they belonged to.
- A keystroke typed while a command was in flight was dropped instead of queued.
- Gateway calls held the state lock across the round trip, and commands ran inside the event loop, so a slow gateway froze input and redraw.
- The panic hook was left installed after the TUI exited, and a signal left the terminal in raw mode.
- The TUI reported a failed send as a successful one.
- An approval is now routed to the session that raised it, not to whichever client asks next, and an approval whose waiting client is gone is denied rather than left to expire.
- A provider stream that failed mid-flight was dropped; it now has a channel and is retried before any output has been shown.
- Compaction could separate a tool call from its result; the pair is now kept together.
- `audit security --format json|yaml` emitted something other than what it says; the daemon endpoint is resolved instead of assuming `18080`; the `config.toml` the daemon writes now parses and takes effect.
- Outbound replies could be cut inside a multi-byte character.
- A tripped cost guard now clears itself, and can be cleared.
- Browser: keys are pressed in a form the browser recognises rather than as script-dispatched events a page can tell are fake; a script that reports an error is no longer counted as a successful action; the action shapes the schema advertises are accepted.
- Computer-use verification that could not run was being counted as one that passed.
- A spaceless script is no longer classified as a "very short message".
- Shutdown lets in-flight writes land before closing the pool.
- The released notes are drafted from this file; a failure to draft them is no longer silent.
- `rustls` is bumped to the release that fixes RUSTSEC-2026-0285, and the web client's shipped and build dependency trees are clear of advisories.

## [0.3.6] - 2026-09-14

### Added
- Android observation via `android_observe`: returns the numbered actionable UI elements and a screenshot from one call, reports the pixel size of each, and warns when the screenshot and the UI tree describe different screens.
- `android_input` can tap by element index using `target`; the target is re-read from the live screen and the tap is refused if the element moved, is no longer clickable, is disabled, or does not match `target_description`.
- `android_input` supports `sequence` for dispatching multiple coordinate taps in a single adb command, useful for controls that auto-fade before the next turn.
- Android text input now escapes device-shell metacharacters, turns newlines into Enter key events, and types non-ASCII via ADBKeyboard when active; otherwise it fails with actionable guidance instead of silently mangling the text.
- `android_ui_tree` now returns a numbered list of actionable elements with class, labels, center, bounds, and clickability/enabled state, rather than raw XML.

### Fixed
- The `device` argument is now honored by `android_screenshot`, `android_observe`, `android_input`, `android_app_manager`, and `android_ui_tree`; each result reports the serial actually acted on, and invalid device values are refused rather than silently falling back.
- Android screenshots are now returned as valid PNG bytes instead of being corrupted by text encoding.
- Android UI dump failures now classify the likely cause (device offline, unsettled screen, secure window, disabled accessibility service) and point to the screenshot fallback for continued work.
- Empty Android UI trees now explain that the screen is likely a game, canvas, or secure surface and recommend using the screenshot, rather than reporting an unexplained failure.
- Fixed matching for the common adb error `device 'emulator-5554' not found`.
- Tracked scripts and generated Android build files no longer leak machine-specific absolute paths.
- Removed vulnerable dependencies by replacing `serde_yml` with `serde_norway`, upgrading `ratatui` to 0.30, and bumping `event-listener` to a patched release.

## [0.3.5] - 2026-09-11

### Added
- Cloud models are discovered from the cloud proxy's `GET /v1/models` instead of a hardcoded list, refreshed lazily (10-minute TTL) when the model picker opens. The picker shows the models the proxy actually serves and drops entries it no longer advertises.
- The model picker lists **Cloud** and **Local** sections independently. A model id served by both (e.g. `deepseek-v4-pro` through the cloud proxy and from a directly-configured provider) now appears in both, and the cloud copy is independently selectable and routes through the proxy.

### Changed
- Authenticated sessions and device pairings are persisted to the shared SQLite store, so login state and paired devices survive a restart. Only domain-separated SHA-256 token digests are written — never plaintext.
- Audit records attribute actions to the real user (and the rate limiter is keyed per user) instead of hardcoded placeholder actors.
- The secret store and filesystem layout are per-instance handles threaded through the gateway rather than process globals. Single-instance behaviour is unchanged — same `~/.syscity` root, same 0600 encrypted store.

### Fixed
- macOS downloads no longer trigger Gatekeeper's "cannot verify the developer" warning: CLI tarballs and desktop builds are Developer ID signed and notarized.
- `system.reload` no longer removes the runtime cloud provider.
- The status bar shows the bare model name for cloud-pinned sessions instead of the internal `cloud/<id>` reference.

## [0.3.4] - 2026-09-10

### Added
- Composer **+** picker with Experts, Skills, and Connectors tabs. Experts is searchable and single-select; Skills and Connectors are multi-select. In sessions already bound to a specific agent, the Experts tab is hidden and the active tab falls back to Skills.
- Attached expert and skill chips are sent with the next message as hidden per-turn context that guides skill loading and expert delegation without being saved in the transcript. Responses are cached separately for different chip selections.
- Skills and Connectors tabs now show a search box once their list exceeds 10 items. Search matches names and descriptions, and each tab has its own no-match row. Switching tabs clears the search.
- Connector chips are enabled automatically on send when they are not already enabled. If enabling fails, the message still sends and a toast shows the failure.

### Changed
- In Marketplace, an expert’s Summon button now keeps its primary style after the expert is installed.

### Fixed
- The chat view now stays pinned to the bottom while message scrolling settles, so late message measurements don’t leave it short of the newest message.
- Markdown messages no longer rebuild from scratch on unrelated re-renders, reducing flicker and scroll jumps.
- Gzip archive member splitting is now exact instead of scanning for magic byte sequences, fixing flaky archive index rebuilds when compressed data contained gzip-header-like bytes.

## [0.3.3] - 2026-09-09

### Added
- Added full English/Chinese localization across the web UI — chat, settings, Knowledge Base, Workspace, onboarding, ask/approval, updates, and Extensions — plus a settings language switcher.
- Added cloud credit controls: account popover with balance badge, daily check-in, one-time signup bonus, invite code redemption, purchasable packs, and recent ledger. A low-balance banner now appears when credit is running out.
- Added usage and credit reporting to completed chat turns when the provider supplies it, and cloud credit exhaustion now surfaces as an `insufficient_credits` error.
- Added per-model credit multiplier labels in the model picker and a cloud-first model selector with vendor logos.
- Added skill and expert package installation from the marketplace, with toast feedback, starter prompt prefill, and live installed/connected/error state.
- Added in-memory SWR caches for the Extensions catalog and Knowledge Base pages.

### Changed
- The web accent palette switched to Syscity indigo.
- Marketplace catalog language now follows the active UI language; switching languages re-syncs instead of serving stale mixed translations.
- Model router provider selection is deterministic across restarts and prefers direct non-cloud providers for duplicated model IDs.
- The model router now honors each provider's configured default model for calls that do not specify a model.
- Multi-query retrieval can be pinned to a specific provider/model and now falls back to the original query when expansion fails.

### Fixed
- Fixed `/sw.js` returning HTTP 500.
- Fixed cached-but-empty marketplace catalogs being served indefinitely; they now self-heal on the next fetch.
- Fixed in-place marketplace upgrades wiping already-cached package contents.
- Fixed failed health probes from extending circuit breaker cooldown and locking providers out after the cooldown expired.
- Fixed collection-filtered sqlite-vec KNN search by using a subquery.
- Fixed cloud provider requests being sent without the `/v1` prefix, which caused 404s and circuit breaker trips.

## [0.3.2] - 2026-09-07

### Added

- feat(ui): titlebar session context strip + PanelLeft sidebar toggle
- feat(chat): defer agent session creation to first message
- feat(ui): sidebar nav highlighting by active view
- feat(kb): document preview in resizable right panel, Titlebar toggle
- feat(kb): cloud backups toolbar chip + popover, progressive page load
- feat(kb): merge KB page with per-file backup and document viewer
- feat(kb): kb.doc_content WS method for document preview
- feat(kb): allow local_gguf embeddings for the knowledge base
- feat(kb): Backup & Sync panel replaces cloud KB management
- feat(cloud): KB backup & sync — cloud.kb.docs/push/pull orchestration over WS
- feat(kb): flat local document list with Agent column
- feat(kb): Knowledge Base view — local per-agent collections + cloud KBs
- feat(ui): show cloud avatar in AccountButton; English cloud banner
- feat(ui): New Session opens a welcome page; session created on first message
- feat(ui): merge marketplace sidebar entries into one Extensions item
- feat(ui): account button in titlebar; split marketplace entry into three
- feat(ui): move workspace toggle from composer toolbar to the Titlebar
- feat(ui): move status dot and theme toggle into the Statusbar zone
- feat(ui): move sidebar header (logo + name + toggle) into the titlebar zone
- feat(ui): align titlebar identity with the sidebar's right edge
- feat(ui): 3-row shell with Titlebar and Statusbar
- feat(desktop): overlay titlebar config + platform command
- feat(release): LLM-drafted release notes via scripts/.env config
- feat(release): full release flow in release.sh — changelog, bump, tag

### Fixed

- fix(rag): enable embeddings in local GGUF context params
- fix(kb): drop duplicated count in backup/restore result notes
- fix(rag): scope vector delete_by_source to a collection
- fix(cloud): flatten /auth/me user identity in cloud.status/cloud.token
- fix(web): wait for WS connection before submitting the OAuth callback token
- fix(cloud): rewrite asset URLs to absolute on the OAuth callback route
- fix(cloud): repair OAuth login flow (console URL + callback route)
- fix(web): substitute {VERSION} in title for dev server and prod build

### Changed

- chore(web): rename app title to "Syscity Agent"
- style(ui): dedicated bg-rail token, left rail sits a step below page
- chore: ignore .e2e-tmp scratch directory
- style(web): tighten sidebar top action spacing
- style: fix ASCII diagram alignment in README
- refactor(ui): rename MarketplaceView to ExtensionsView
- style(ui): move workspace toggle to the far right of the Titlebar
- style(ui): workspace toggle icon → lucide PanelRight
- feat(ui): pane-following chrome colors for Titlebar and Statusbar
- chore(desktop): grant core window/event capabilities

## [0.3.1] - 2026-09-04

### Highlights

- **Cloud features on by default in shipped builds, with a `--nocloud` opt-out**: release artifacts (CLI + desktop) and `./scripts/build.sh` compile the `cloud` feature by default; `syscity start --nocloud` disables cloud at runtime (propagated through background start and self-update restarts). Source `cargo build` still contains no cloud code (§2.7).

### Added

- `/goal` durability: round-level checkpoint hardening (atomic writes, TaskRegistry drain on shutdown), mid-round resume (an in-flight round continues from its checkpointed messages instead of restarting), per-goal token accounting, terminal outcome write-back to the parent session, and a `syscity goal list/resume/cancel` CLI
- Eval: suite token cost reported in TrialResult/Suite Summary, auto-appended eval ledger (`evals/ledger.md`), release-gate iteration loop recipe, and machine-enforced gate integrity (pre-commit + CI checks against threshold tampering)

### Changed

- `./scripts/build.sh` defaults to cloud features; `--nocloud` opts out and the old `--cloud` flag is removed

### Fixed

- A `[cloud]` config section without an explicit `enabled` key silently disabled cloud (serde `bool` default); it now shares the env-aware on-by-default value
- CI: publish one-line installers to GitHub Pages

## [0.3.0] - 2026-09-02

### Highlights

- **Syscity Cloud platform** (default-off `cloud` feature): account sign-in with popup + callback, a marketplace to browse and install experts/skills/connectors, cloud model / search / knowledge-base providers, device binding with usage & subscription display, and cloud-provisioned connectors — all double-gated behind the feature.
- **Document authoring**: slides canvas pipeline (`write_report format=slides` with live preview and PPTX export), full `write_document` coverage via authored-HTML docx/xlsx slices, chart/diagram generation (`svg_to_png` + `generate_chart`) with image embedding, and a document-authoring skill.
- **Closed-loop harness / eval**: turn feedback buttons with an eval dashboard, layered scorer wired into governance-weighted verdict gates, compression quality gating, human-review sampling, online monitoring, and a governed regression suite (`badcase-run`) — plus online sampling, a low-retention compression gate, feedback ops aggregation, and N=1 online shadow replay.
- **CLI migrated to WebSocket RPC**: agents, cron, skills, providers, plugin, device, admin, and audit commands now speak WS instead of REST.
- **Desktop & remote**: remote gateway connection mode (desktop and mobile), reuse of an already-running gateway, an in-web tool approval UI (modal + sidebar badge), and a WeChat Official Account channel.

### Added

- WS methods: `agents.*` (default/memory/import/export/config), `audit.*`, `cron.*`, `skills.*`, `providers.fallback`, `plugins.reload_all`, `device.pairing`, `mcp`, `security gate/allowlist/status`
- Marketplace: expert summoning, connector WS/HTTP surface + events, MCP connector abstraction (catalog sync, lifecycle DSL, bundled skills, persistent state)
- Office: slides rich text, anchoring, gradients, PPTX export; docx/xlsx authored-HTML slices; svg_to_png + generate_chart tools; docx image embedding
- Cloud: login/token/status/logout endpoints, `cloud_kb` tool, cloud search provider, OpenAI-compatible cloud model provider
- Site: per-platform download buttons (macOS Apple Silicon / Intel split), tab-switched install commands, pricing (USD on EN / RMB on zh), a Syscity Cloud section, light demo GIF with EN/中文 switcher, favicons
- Windows installer (`install.ps1`), `--cloud` build flag
- Release: CHANGELOG-driven release notes with auto-notes fallback; release artifacts published to Cloudflare R2 and served via the `syscity-releases` worker

### Changed

- Sidebar account/login moved to the top and bottom rows; composer merges image/file into one attach button; marketplace gets a full-screen view
- Desktop: reuse an already-running gateway; remote gateway connection mode with unified frontend HTTP base
- Site hero install tabs, larger platform icons, enlarged mobile screenshots

### Fixed

- CI: dropped the stale `engine_metrics` field, gated wechatmp webhooks behind the feature, hoisted `routes` above `r2_buckets` in the releases worker config
- Bumped wasmtime 45.0 → 46.0 for RUSTSEC-2026-0269

## [0.2.2] - 2026-08-24

### Highlights

- **Kernel write fences on all three desktop platforms**: `workspace_only` command tools (shell / process / code_exec) now run inside macOS Seatbelt, Linux Landlock, and Windows AppContainer + Job Object sandboxes — the agent can no longer write outside the workspace, enforced by the OS kernel, fail-closed.
- **Fresh-context goal loops ("Ralph" mode)**: `/goal --fresh` runs each round in a brand-new seedless sub-agent with a validated `handoff` JSON contract; round notes are browsable in the workspace, and interrupted goals are suspended with a structured `blocked_reason` until `/goal resume`.
- **Human-in-the-loop `ask_user` tool** with a web modal — agents can ask blocking questions mid-turn.
- **Per-turn observability**: full-fidelity turn records under `~/.syscity/turns/` plus SQLite metrics and a `syscity observe {stats,list,show,export,prune}` CLI.
- **Online self-update** for CLI, daemon, and desktop (minisign-signed updater bundles; verify-then-apply with SHA-256).

### Added

- Claude-Code-compatible shell hooks (`~/.syscity/hooks.json`): PreToolUse / PostToolUse / UserPromptSubmit / Stop with deny/ask/block decisions, fail-open by design
- Runtime invariant registry: modules register their own checks, `syscity invariants [--json]` runs them all, enforced by static analysis
- Content-addressed attachment store (`~/.syscity/attachments/sha256/…`) with dedup and `observe prune` GC
- Report artifacts now live in each agent's own workspace, served at `/api/v1/artifacts/@<agent>/…`
- Agent workspace file browser in the web UI (`workspace.list` / `workspace.read`)
- `screen_ui_detect` tool (OmniParser) with automatic fallback when the a11y tree is empty
- Post-execute tool hooks with block-with-feedback
- Cron run digest appended to `workspace/cron-log.md`
- Durable compaction: boundaries persisted, tool pairs kept, overflow retries once
- Crash-recovery: orphaned in-flight tasks marked failed at startup; session repair with `TOOL_OUTCOME_UNKNOWN` sentinel
- Eval framework in CI: deterministic YAML validation on every push, nightly `ci_smoke` smoke run against a live LLM (non-blocking, opens a tracking issue on failure), manual `release_gate` before tagging

### Changed

- Todo tool is now whole-snapshot replace (`{"todos": [...]}`); plans clear automatically on each new turn
- File writes guarded by read-before-edit version tracking
- Oversized tool outputs spill to disk (path-aware exemptions), shell keeps output tails
- Current time moved out of the system prompt into a per-request state snapshot (keeps the prompt prefix byte-stable for KV-cache reuse)
- Secrets masked on all config surfaces; `config.set` uses revision CAS (`REVISION_CONFLICT` on stale writes)
- `web_fetch`: stable error codes, per-hop redirect revalidation, non-2xx returned as result
- Unix process spawns report the terminating signal and kill the whole process group
- Grounding & honesty rules in the default system prompt: cite only tool-result facts, surface source conflicts, label prior knowledge as unverified

### Fixed

- Windows builds: gated Unix-only code paths; verified continuously via the zig cross-compile harness
- LLM judge hardened for evals: JSON recovery from prose, format-correction retry, declared-dimension gating, normalized threshold keys
- E2E tests allocate ports dynamically (no more "Failed to bind gateway" flakes)
- Desktop release pipeline: macOS deployment target pinned for llama.cpp, updater signing key rotated, updater manifests generated for tauri v2, desktop bundles collected from the workspace-root target dir

## [0.1.2] - 2026-06-11

### Added

- Initial release of Syscity AI Assistant
- Core agent architecture with tool system
- SQLite persistence for sessions and memory
- Provider abstraction supporting OpenAI and Anthropic APIs
- CLI with interactive chat mode
- Web search and fetch tools
- File operations (read, write, edit, glob)
- Shell command execution
- Code execution with Python sandbox
- Todo/task management
- Session search with FTS5
- Dual memory architecture (procedural + user model)
- Context compression strategies
- Iteration budget management
- Autonomous skill creation with security guard
- Subagent delegation
- Persistent assistant spawning
- Assistant mesh for inter-assistant communication
- MCP (Model Context Protocol) integration
- Security module with auth, allowlist, and rate limiting
- Cron scheduler for recurring tasks
- Telegram channel integration
- Discord channel integration
- Slack channel integration
- Message formatting for all channels
- Docker deployment configuration
- Systemd service configuration
- Kubernetes manifests
- GitHub Actions CI/CD workflows
- Example skills (weather, news, calculator, todo, reminder)
- Comprehensive documentation

### Changed

- Relicense project from MIT to Apache-2.0

## [0.1.1] - 2026-06-04

### Changed

- Upgrade `sqlx` 0.7 -> 0.8.6 (security fix)
- Upgrade `wasmtime` 15 -> 45.0.0 (security fix)
- Remove `rustls-pemfile` and `rsa` from dependency tree

## [0.1.0] - 2024-01-01

### Added
- Initial project setup
- Basic structure and CI
