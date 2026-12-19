# Windows Computer Driver

The `syscity-computer` Windows adapter speaks to Windows directly through
Win32, `SendInput`, GDI capture and native UI Automation (UIA) COM. The legacy
PowerShell + .NET tools remain in the tree as an explicit rollback path. They
are not the default backend for capture, input or UI-tree reading.

This document covers the native contracts, the rollback switches, the
permission and security boundaries, and the gaps that still require a real
Windows host. For the cross-platform trait and turn engine, see
[modules/computer.md](modules/computer.md).

## Status at a glance

| Subsystem | Default on Windows | Implementation |
|-----------|--------------------|----------------|
| Screenshot / display geometry | native | GDI `BitBlt` with `CAPTUREBLT`; WGC and DXGI ladder slots are registered as unavailable in this build |
| Pointer and keyboard input | native | `SendInput`, owner-bound held-input ledger, cleanup barrier |
| UI tree and semantic actions | native | COM UIA on a dedicated MTA worker thread with immutable looks and token preflight |
| Observation / preflight | native | `ObservationBinding`, epoch, ordered fail-closed checks before dispatch |
| Window management, process control, clipboard | legacy | PowerShell / .NET tools; not routed through `SendInput` |
| NOCA sidecar | not implemented | contingency only; see below |

The pure capture, geometry, input, ledger, preflight, root and UIA state
machines compile and are tested on every host with fake providers. The
Win32/COM layer is compiled for `x86_64-pc-windows-gnu` in cross-target checks;
live behavior is verified only on a real interactive Windows desktop.

## Rollback switches

Every native subsystem reads its switch at adapter/tool construction time.
Unset means enabled. Values `0`, `false`, `no` and `off` disable it;
`1`, `true`, `yes` and `on` enable it. An unrecognized boolean leaves that
subsystem at its default (enabled) rather than silently disabling it.

| Variable | Effect |
|----------|--------|
| `SYSCITY_WINDOWS_NATIVE_CAPTURE=0` | Use the legacy PowerShell `System.Drawing.CopyFromScreen` screenshot path |
| `SYSCITY_WINDOWS_CAPTURE=gdi\|dxgi\|wgc` | Pin a capture provider. An unavailable pin fails closed; no different native backend is silently substituted |
| `SYSCITY_WINDOWS_NATIVE_INPUT=0` | Use legacy PowerShell / .NET `SendKeys` and `mouse_event` for desktop input |
| `SYSCITY_WINDOWS_NATIVE_UIA=0` | Use the legacy PowerShell `UIAutomationClient` tree and path-based actions |
| `SYSCITY_WINDOWS_NATIVE_PREFLIGHT=0` | Skip native preflight and return `Proceed` (input ledger and runtime structural checks still apply) |

An invalid `SYSCITY_WINDOWS_CAPTURE` value logs a warning and leaves capture
unforced. All four native switches disabled reproduces the pre-plan legacy
behavior (`WindowsNativeSwitches::legacy_only()`).

Native input never falls back to `SendKeys`, `mouse_event`, `PostMessage` or
`SendMessage` on its own. A native input failure is returned as a refusal or
uncertain delivery; rollback requires the explicit switch.

Fallback to legacy happens only for an unsupported native environment:

- **Capture:** `GeometryUnknown` or `BackendUnavailable` from the native
  runtime, with no `SYSCITY_WINDOWS_CAPTURE` pin. A forced backend, oversized
  frame, bad region or any other capture failure is returned, not downgraded.
- **UIA:** missing runtime, `NoDisplay`, `UnsupportedPlatform`, or unavailable
  physical display geometry. Stale tokens, missing targets and unsupported
  patterns are refused, not retried through PowerShell.
- **Input:** no automatic fallback at all.

`include_cursor` is native-only. If the native capture runtime is unavailable
or falls back to legacy PowerShell, `include_cursor: true` returns an error
instead of reporting a cursor that is not in the image.

## Coordinates, DPI and multi-monitor

- The coordinate space is the **physical virtual desktop**: one rectangle
  covering every monitor, including negative origins when a monitor sits to
  the left of or above the primary display.
- Before probing display geometry, the native runtime requests
  Per-Monitor-V2 DPI awareness (or checks the effective context the host set)
  and reports whether it is actually active. If awareness or any monitor
  scale cannot be established, geometry-dependent actions fail closed
  instead of mixing logical points and physical pixels.
- `VirtualDesktop` records the union bounds and each monitor's scale. Mixed
  DPI desktops are allowed only when every scale is known.
- Pointer normalization maps the virtual-desktop rectangle to `0..65535` and
  uses `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`, so negative-origin
  and multi-display points round-trip through `SendInput`.
- Capture metadata reports `width`, `height`, `region`, `display_id`,
  `display_scale`, `scale` and `coordinate_space_known`. A screenshot is in
  physical pixels; callers must not treat it as logical points on a scaled
  display.
- A window's identity is `HWND + PID + process creation time`. A raw HWND is
  never treated as stable identity: PID reuse or a recreated window produces a
  different identity and invalidates old root/window tokens.

## Capture

The native path lives in `platform_windows/capture.rs` (service, ladder,
geometry, PNG encoder) and `platform_windows/win32.rs` (Win32 providers).

- **Backend ladder.** The service orders providers WGC → DXGI → GDI. In this
  build WGC and DXGI are explicit unavailable placeholders with diagnostic
  reasons; the GDI provider is the concrete Win32 implementation. Forcing
  `SYSCITY_WINDOWS_CAPTURE=wgc` or `dxgi` therefore fails with
  `backend unavailable`; leaving it unset selects GDI.
- **GDI semantics.** `BitBlt(SRCCOPY | CAPTUREBLT)` copies the real screen
  pixels for the requested virtual-desktop region. It preserves occlusion:
  covered windows show what is actually on screen. Window capture takes the
  window's current screen rectangle and captures the screen there; it does
  not use `PrintWindow` or compositor-side replacement pixels. A minimized or
  hidden window is refused and must be restored and re-observed explicitly.
- **Cursor.** Cursor inclusion is opt-in (`include_cursor`, default off, which
  matches existing screenshot behavior and avoids surprising pixel diffs).
  When requested, the GDI provider reads `GetCursorInfo` / `GetIconInfo` and
  composites the cursor with `DrawIconEx`. Metadata records whether it was
  included, whether its position was known, its position and visibility.
- **Freshness.** `fresh: true` bypasses the capture cache. Non-fresh captures
  may reuse a cached frame only while the geometry generation matches; input
  and geometry changes invalidate it.
- **Limits.** Frames over 100,000,000 pixels are rejected before allocation
  or PNG encoding. Zero dimensions and mismatched RGBA buffers are rejected.
- **Output.** PNG is encoded without an external image dependency. The
  screenshot and `screenshot_fresh` adapter methods and the
  `windows_screenshot` tool (including the region-wins-over-window rule)
  route through this path by default. The tool exposes `include_cursor`,
  `fresh`, backend and geometry diagnostics.

## Input

`platform_windows/input.rs` defines the platform-independent batch model,
service and ledger; `win32.rs` supplies the `SendInput` backend.

### Actions and batching

Supported native actions are move, click, double-click, drag, vertical and
horizontal wheel scroll, Unicode text, named keys and hotkeys (single key via
`key`, multiple keys via `hotkey`). Window management remains in the legacy
tool.

- Records are built in order. A batch without delays is sent as one ordered
  `INPUT` array, chunked at 64 records. Delayed sequences are split at time
  boundaries with an absolute monotonic deadline.
- Mouse buttons are paired (down before up); a batch with unmatched button
  state is rejected before dispatch. Drags always release the button on the
  normal path, and cleanup covers failure paths.
- Wheel amounts are multiples of the 120-unit detent; direction is explicit
  (`up`/`down`/`left`/`right`). Coordinates outside the virtual desktop are
  refused.
- Text is literal UTF-16 code units, including surrogate pairs for emoji and
  special characters such as `+ ^ % ~ ( ) { }`. It is **not** `SendKeys`
  syntax. There is no clipboard paste fallback and no hidden clipboard write.
- Named keys are a fixed allowlist. An unknown key, empty text, empty hotkey,
  hotkey without a non-modifier key, or duplicate/invalid combination is
  refused before any input event.
- IME composition is not managed by the driver. The driver injects literal
  Unicode/key events and reports dispatch facts; it does not claim that an
  application or IME committed composed text. Verification remains the
  caller's read-back job.

### Delivery outcomes

`SendInput` reports how many records it accepted. The service does not claim
more than that:

- A complete accepted count is dispatched; evidence distinguishes verified
  from unverified delivery.
- A partial count settles only the accepted prefix. The remainder is
  `not_run` and is never replayed automatically.
- A backend failure after a call may have taken effect is
  `DeliveryUncertain` with `mutation_may_have_occurred`; it is not retried.
- A call that returns after the deadline is not presented as cancelled. If it
  may have changed state, it is uncertain.
- Refusals are `ActionEffect::Refused`, `DeliveryDisposition::NotDelivered`,
  with a recovery instruction.

### Held-input ledger and cleanup

`HeldInputLedger` is bound to an owner (session, run and step). It records
every key/button-down that the native backend accepted and clears it only
when a matching release is confirmed.

- Cleanup releases buttons first, then non-modifier keys in reverse order,
  then modifiers in reverse order.
- A cancellation, timeout, partial send, uncertain result or process/script
  failure leaves pending state recorded. The ledger does **not** assume a
  release happened because an error was returned.
- While cleanup is pending, failed or unknown, `input_ready()` is false and
  new input is refused with `InputNotReady`. A successful cleanup resolves the
  block; an unresolved one blocks until cleanup succeeds or an operator
  intervenes.
- Session checkpoints record the cleanup state and pending-input flag. A
  resumed run never treats an unresolved held input as clean.

### Desktop and permission boundaries

Native input is for the live interactive user desktop, not background
injection:

- Requires a connected/interactive session and the `Default` input desktop.
  A locked workstation, secure desktop (`Winlogon`) or disconnect refuses
  with `SecureDesktop` / `WrongSession`.
- UIPI and process integrity mismatch (for example a lower-integrity gateway
  targeting an elevated window) refuses with `UipiDenied`; the driver does not
  elevate or bypass UIPI.
- No automatic focus, restore, activation, `PostMessage` or `SendMessage`.
  Pointer actions require a live hit-test match; focus-dependent actions
  require the expected foreground/focus. A mismatch is refused with
  `FocusChanged`, `Occluded` or `TargetMissing`.
- Clipboard is a separate explicit tool, never an implicit `type`/click
  backend. The driver does not perform `PASTE` or auto-paste.

## UI Automation and semantic actions

`platform_windows/uia.rs` contains the look model, pattern authority and
client; `uia_worker.rs` holds framing, request lifecycle and the client
protocol; `win32.rs` hosts the COM implementation.

### Worker model

- The COM UIA worker is a dedicated **MTA thread** inside the gateway process,
  reached over a length-prefixed JSON worker protocol. It is not a separate
  worker process in this build. The worker thread keeps COM
  `IUIAutomation` objects and UIA element/pattern references off the Tokio
  runtime, and every request carries an ID, deadline and generation.
- A worker timeout, protocol error or backend failure marks the request and
  restarts the worker. The generation advances, pending requests are
  terminated and late responses from the old generation are rejected.
- A request already in a mutating COM call never becomes a blind replay:
  failures report `mutation_may_have_occurred` / uncertain delivery. Old
  worker generations cannot resolve old looks.
- Frames are capped at 32 MiB, pending requests at 64, and requests carry a
  5-second default deadline.

### Scoped reads, looks and tokens

- A read targets an exact `HWND + PID + process creation time`, never a title
  or foreground guess. A child outside that process scope is not followed.
- Reads are bounded BFS with depth, node, child-count and deadline limits
  (up to 32 levels, 10,000 nodes, 10,000 children per node). Truncation is
  reported rather than implied complete.
- The look store keeps at most **8 immutable native looks** in LRU order. The
  ninth evicts the oldest. Element tokens are opaque (`uat_…`); they resolve
  only through the look store, not by re-walking a path.
- Worker restart, generation change or any mutating action invalidates looks
  and advances the observation epoch. A stale or evicted token is refused
  with a recovery instruction to re-read the tree; it never falls back to
  clicking the coordinates where the element used to be.

### Pattern authority and sensitive controls

- Semantic actions require the element to declare the corresponding UIA
  pattern: `Invoke`, `Toggle`, `SelectionItem`, `ExpandCollapse`, `Value`,
  `RangeValue`, `Scroll` or `Focus`. Unsupported means refused; there is no
  coordinate or physical-input fallback.
- Read-only `Value` / `RangeValue` controls do not advertise mutation.
  `Focus` rechecks `IsEnabled` and `IsKeyboardFocusable` before calling.
- Password/protected elements are redacted at sanitisation: values are
  dropped and public actions cleared. Every semantic get, set or action on
  them fails closed with a sensitive-target refusal.
- After an accepted provider action, a safe read-back is attempted and
  included in evidence. If read-back fails, the provider acceptance is kept
  but delivery/verification is not overstated.
- `Scroll` reports completed provider steps separately from requested steps.
- Semantic failures carry structured refusal/evidence, including the refusal
  code and recovery text, rather than only a string error.

The UIA tool and the adapter both use native looks by default. Since the
legacy tool uses child-index paths, acting on a snapshot produced by the
legacy path while native UIA is enabled is refused as stale rather than
reinterpreted as a native token.

## Observation, preflight and evidence

`platform_windows/preflight.rs` defines the pure evaluator;
`platform_windows/runtime.rs` fills it from live Windows state; and
`session/preflight.rs` connects it to `ComputerSession`.

### What preflight checks

Checks run in a fixed fail-closed order, and an unknown fact is a refusal:

1. Session connected and matching the bound session.
2. Input desktop is interactive `Default`; secure/locked/unknown refuses.
3. Permission/integrity is granted (UIPI mismatch is `UipiDenied`).
4. The native backend and input layer are available and input is ready
   (cleanup not pending/failed).
5. An observation exists, its epoch is current, it is not older than 30
   seconds, and its sequence/identity match.
6. Sensitive screen/target checks.
7. Target window/process identity and generation still match: PID reuse,
   window replacement or geometry changes refuse.
8. Window is visible and not minimized; bounds match the observation.
9. Focus/foreground match when the action requires it.
10. Pointer hit-test/occlusion matches for pointer actions.
11. Semantic token/look/generation/role/bounds match for semantic actions.
12. Pointer point lies in the known virtual desktop and display scale is
    known.

Refusal codes are `stale_observation`, `focus_changed`, `geometry_changed`,
`minimized`, `occluded`, `target_missing`, `wrong_session`,
`secure_desktop`, `uipi_denied`, `permission_unavailable`,
`backend_unavailable`, `input_not_ready` and `target_sensitive`. Each refusal
carries a recovery instruction.

Preflight does not activate, focus or restore anything. It reports that the
plan no longer holds and asks the caller to re-observe or change target.

### Epochs, batches and evidence

- A successful observation records an `ObservationBinding` (backend,
  display/scale, app PID and process generation, window identity/generation
  and bounds, coordinate-space validity, capture time/sequence). When the
  binding changes, the session's observation epoch advances.
- After any action that may have changed the desktop—including a refused
  cleanup, partial input or uncertain UIA mutation—the observation is
  invalidated and looks are dropped. A plan made against the old observation
  cannot be replayed against the new desktop. The same applies after a
  worker restart.
- Batch admission takes one observation and one desktop-input lane for every
  action. If action N is refused, actions N.. are marked `not_run` and are
  not dispatched; earlier completed actions remain completed and are not
  rolled back by this layer (file rollback remains with `RollbackManager`).
  A stop/uncertain action ends the batch without replay.
- `ActionEvidence` carries effect, delivery disposition, retry/recovery,
  native backend, dispatched/uncertain flags, cleanup state and any preflight
  refusal. Cleanup pending or failed is surfaced as an unverifiable/blocked
  result, not clean success.
- `ComputerSession` records the latest binding and epoch, stores the last
  structured refusal, includes preflight timing/outcome in step data, and
  writes observation/cleanup/held-input state into checkpoints. Resume
  requires a fresh observation and does not reset unresolved input cleanup.

`SYSCITY_WINDOWS_NATIVE_PREFLIGHT=0` returns `Proceed` from the evaluator, but
the input service's button-pairing and ledger readiness checks still refuse
unsafe dispatches.

## Legacy path

The legacy PowerShell tools remain available for rollback and for functions
not yet migrated:

- **Screenshot:** `System.Drawing.CopyFromScreen` via PowerShell. It has no
  DPI contract, multi-display negative-origin support, DWM-aware capture,
  cursor compositing or native metadata. `SYSCITY_WINDOWS_NATIVE_CAPTURE=0`
  selects it; native capture may downgrade to it only for an unsupported
  desktop when no backend is pinned.
- **Desktop control:** `SendKeys.SendWait` and legacy `mouse_event` for
  pointer/keyboard actions. Window list/activate/move/resize/minimize/
  maximize/close and inspection remain on PowerShell in this phase.
  `SYSCITY_WINDOWS_NATIVE_INPUT=0` selects the legacy input actions.
- **Accessibility:** PowerShell + `UIAutomationClient`, path-based child
  index traversal and actions. `SYSCITY_WINDOWS_NATIVE_UIA=0` selects it.
- **Clipboard and notifications:** stay on PowerShell. Clipboard is not part
  of the native action transaction.
- **Generic PowerShell:** remains an explicit tool with its own capability
  boundary; it is not the backing implementation of native capture, input or
  UIA.

## NOCA Windows sidecar contingency

The plan's fallback—running NOCA's Windows `computer_controller` as a local
sidecar behind `WindowsComputerAdapter`—is **not implemented, not wired, and
not enabled** in this tree. The default and rollback paths above are the only
operational backends.

It is a contingency for the case where native Rust qualification on the
target Windows matrix cannot meet the required deadline/protected-value/
pattern-authority/generation/security bar, or where packaging cost becomes
unacceptable. If adopted, the intended contract is:

- **Scope:** only NOCA's Windows computer controller and the shared HTTP/TLS
  auth pieces. Do not import its Go CLI, OpenShell, agent/planner/assessor,
  router/guardrails or unrelated controllers.
- **Isolation:** compile-time `cfg(windows)` and explicit opt-in. A local
  loopback HTTPS sidecar with a bearer token and pinned CA/certificate;
  token and private key stored in a restricted local directory and never
  logged. syscity owns start, health check, crash restart and shutdown.
- **Adapter mapping:** screenshot ↔ visual root/capture; UI tree/semantic
  actions ↔ semantic root/snapshot/native look; `DesktopAction` ↔ NOCA
  action transaction while preserving root/state/epoch; evidence and
  preflight refusals map to syscity types, not generic `ToolFailed` strings.
- **Invalidation:** NOCA's controller is in-memory. A sidecar restart or
  crash invalidates roots, looks and ids; syscity must discard its cached
  snapshots/looks and require fresh observation. Pending or uncertain sidecar
  actions must not be replayed blindly.
- **No dual authority:** native Rust capture/input/UIA and the sidecar must
  not both be active by default. Clipboard stays with syscity or remains an
  explicit independent tool.
- **Licensing:** keep NVIDIA's Apache-2.0 `LICENSE`, `NOTICE`, third-party
  notices and copyright attribution for any imported NOCA code; do not merge
  it without attribution.
- **Acceptance before enablement:** disposable Windows VM runs for
  install/start/stop/crash-restart, HTTPS/CA/token verification, the
  `ComputerAdapter` contract, session/eval flows, and latency/CPU comparison
  with the native path, plus packaging/firewall/service/uninstall
  documentation.

## Qualification and known gaps

### Automated checks

These run on any host (with Windows target checks cross-compiled from macOS):

```bash
cargo fmt --all -- --check
cargo test -p syscity-computer --all-features
cargo clippy -p syscity-computer --all-features -- -D warnings
cargo check -p syscity-computer --target x86_64-pc-windows-gnu --tests
cargo clippy -p syscity-computer --target x86_64-pc-windows-gnu -- -D warnings
```

`cargo clippy --all-features --target x86_64-pc-windows-gnu` is not the
supported cross check here because the `ort-sys` feature requires Windows
prebuilt binaries that are not available in this checkout; the plain Windows
target checks the Win32 code without that feature.

Unit tests cover virtual-desktop negative origins, mixed DPI and scale
comparison, the fake capture ladder and forced-backend behavior, pixel and
freshness rules, literal UTF-16 text and key/hotkey parsing, wheel detents,
button pairing, partial/unknown sends, cleanup ordering and blocking, worker
framing/generation/timeouts/late replies, look eviction, protected controls,
pattern authority, readback failure, preflight refusal codes, epoch
invalidation, batch `not_run`, and checkpoint state. The legacy PowerShell
script tests remain for the rollback path.

### Live Windows qualification

The dedicated probe is a read-only desktop check; it never injects input or
mutates windows:

```powershell
cargo test -p syscity-computer --all-features live_windows_desktop_qualification_probe -- --nocapture
```

It prints `SKIP (live Windows qualification): …` and returns without passing
when Per-Monitor-V2 DPI awareness is unavailable, display geometry or any
monitor scale is unknown, the input desktop is not the interactive `Default`
desktop (for example locked or secure), input permission is unavailable, or
`WindowFromPoint` resolves no window at the desktop center. A successful run
reports display count, awareness, input desktop and permission.

A full manual qualification on a disposable Windows 10/11 VM (never a
developer's primary desktop) should still cover:

- 100%, 125%, 150%, 200% and mixed DPI, multi-monitor and negative-origin
  pointer placement, region and window capture, `screenshot_fresh` and cursor
  inclusion.
- Click/double/right/middle, drag (including failure mid-drag), vertical and
  horizontal scroll, Unicode/emoji/special-character text, hotkeys and
  unknown-key refusal.
- Locked workstation, UAC secure desktop, disconnected session, elevated
  target/UIPI mismatch and cleanup blocking after an interrupted drag.
- UIA tree reads with truncation, token resolution, press/toggle/select/set
  value/scroll/focus, stale-token refusal after tree/window change, password
  redaction and refusal to write, worker restart and generation invalidation.
- Checkpoint/resume after a pending cleanup or mid-batch stop, and
  verification settling after partial/uncertain deliveries.

### Gaps in this build

- **No live Windows run was possible on the macOS arm64 development host.**
  Win32/COM behavior is cross-compiled and pure logic is host-tested; the
  probe and manual matrix above remain required before claiming Windows
  qualification.
- **WGC and DXGI are not implemented.** The ladder and service support them
  and the GDI fallback is functional, but the two modern providers are
  explicit unavailable placeholders in `win32.rs`. There is no dirty-rect or
  continuous frame stream for `PerceptionHub` yet.
- **The UIA worker is an in-process MTA thread, not a separate worker
  process.** It keeps COM off the async runtime and restarts/generations on
  failure, but a hard COM hang in the thread relies on the worker deadline
  and instance drop rather than process kill isolation.
- **Window management and clipboard remain legacy PowerShell.** They are not
  part of the native input transaction; no native window manager or clipboard
  action exists yet.
- **IME composition is not driven or verified.** Literal Unicode/key
  injection is supported; composed IME results depend on the target and must
  be verified by read-back.
- **The NOCA sidecar is only a documented contingency.** No sidecar client,
  process supervision, TLS provisioning or licensing bundle is checked in.
