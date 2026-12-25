# Windows Computer Driver

The `syscity-computer` Windows adapter speaks to Windows directly through
Win32, `SendInput`, Windows.Graphics.Capture (WGC) / DXGI / GDI capture, native
UI Automation (UIA) COM in the separate `syscity-uia-worker` process, and native
Win32 window-management, clipboard and tray-notification APIs. The legacy
PowerShell + .NET tools remain in the tree as an explicit rollback path behind
environment switches. They are not the default backend for capture, input,
UI-tree reading, window management, clipboard or notifications.

This document covers the native contracts, the rollback switches, the
permission and security boundaries, and the gaps that still require a real
Windows host. For the cross-platform trait and turn engine, see
[modules/computer.md](modules/computer.md).

## Status at a glance

| Subsystem | Default on Windows | Implementation |
|-----------|--------------------|----------------|
| Screenshot / display geometry | native | WGC → DXGI Desktop Duplication → GDI `BitBlt` (`CAPTUREBLT`) provider ladder with per-monitor tiles and D3D11 staging readback |
| Pointer and keyboard input | native | `SendInput`, owner-bound held-input ledger, cleanup barrier |
| UI tree and semantic actions | native | COM UIA in a separate `syscity-uia-worker` process (framed JSON over stdio) with immutable looks and token preflight; in-process MTA thread only as an explicit limited fallback |
| Observation / preflight | native | `ObservationBinding`, epoch, ordered fail-closed checks before dispatch |
| Window management | native | Win32 `EnumWindows` / `GetWindowRect` / `ShowWindowAsync` / `SetForegroundWindow` / `SetWindowPos` / `PostMessageW` with identity rechecks; legacy PowerShell behind a switch |
| Clipboard and notifications | native | Win32 `CF_UNICODETEXT` clipboard and `Shell_NotifyIconW` tray balloons; legacy PowerShell behind switches; notification listening remains unsupported |
| NOCA sidecar | not implemented | contingency only; see below |

The pure capture, geometry, input, ledger, preflight, root and UIA state
machines compile and are tested on every host with fake providers. The
Win32/COM layer is compiled for `x86_64-pc-windows-gnu` in cross-target checks;
live behavior is verified only on a real interactive Windows desktop.

Windows release installers bundle a signed `syscity-uia-worker.exe` beside
`syscity-desktop.exe` (Tauri `bundle.externalBin` in
`desktop/tauri.windows.conf.json`, staged from `desktop/binaries/` by
`.github/workflows/release.yml`), so native UIA works after installing the
desktop bundle. Source builds must build the worker and place it beside the
gateway binary or point `SYSCITY_WINDOWS_UIA_WORKER` at it:

```powershell
cargo build --release -p syscity-computer --bin syscity-uia-worker
# copy target/release/syscity-uia-worker.exe beside the gateway/desktop exe,
# or set SYSCITY_WINDOWS_UIA_WORKER to its absolute path
```

## Rollback switches

Every native subsystem reads its switch from the process environment:
runtime-backed capture, input, UIA and preflight read it when the adapter is
constructed, while the window-management, clipboard and notification tools
evaluate it per tool call. Unset means enabled. Values `0`, `false`, `no` and
`off` disable it; `1`, `true`, `yes` and `on` enable it. An unrecognized
boolean leaves that subsystem at its default (enabled for the native switches,
off for `SYSCITY_WINDOWS_UIA_INPROCESS`) rather than silently disabling it.

| Variable | Effect |
|----------|--------|
| `SYSCITY_WINDOWS_NATIVE_CAPTURE=0` | Use the legacy PowerShell `System.Drawing.CopyFromScreen` screenshot path |
| `SYSCITY_WINDOWS_CAPTURE=gdi\|dxgi\|wgc` | Pin a capture provider. An unavailable pin fails closed; no different native backend is silently substituted |
| `SYSCITY_WINDOWS_NATIVE_INPUT=0` | Use legacy PowerShell / .NET `SendKeys` and `mouse_event` for desktop input |
| `SYSCITY_WINDOWS_NATIVE_UIA=0` | Use the legacy PowerShell `UIAutomationClient` tree and path-based actions |
| `SYSCITY_WINDOWS_NATIVE_PREFLIGHT=0` | Skip native preflight and return `Proceed` (input ledger and runtime structural checks still apply) |
| `SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0` | Use the legacy PowerShell window inspection, listing, activation, close, geometry, move and resize actions |
| `SYSCITY_WINDOWS_NATIVE_CLIPBOARD=0` | Use the legacy PowerShell `System.Windows.Forms.Clipboard` read/write path |
| `SYSCITY_WINDOWS_NATIVE_NOTIFICATION=0` | Use the legacy PowerShell `NotifyIcon.ShowBalloonTip` send path |
| `SYSCITY_WINDOWS_UIA_INPROCESS=1` | Explicit limited fallback: run `IUIAutomation` on an in-process MTA thread instead of `syscity-uia-worker` (default off; this does not select the PowerShell UIA path) |
| `SYSCITY_WINDOWS_UIA_WORKER=<path>` | Override the `syscity-uia-worker.exe` executable path. An empty value is ignored with a warning; otherwise the worker is looked for next to the running executable (and in its parent target directory when running from Cargo's `deps` directory) |

An invalid `SYSCITY_WINDOWS_CAPTURE` value logs a warning and leaves capture
unforced. With every `SYSCITY_WINDOWS_NATIVE_*` switch turned off (`=0`) and
`SYSCITY_WINDOWS_UIA_INPROCESS` off (equivalent to
`WindowsNativeSwitches::legacy_only()`), the pre-plan legacy behavior is
reproduced.

Native input never falls back to `SendKeys`, `mouse_event`, `PostMessage` or
`SendMessage` on its own. A native input failure is returned as a refusal or
uncertain delivery; rollback requires the explicit switch. Window management,
clipboard and notification tools also never silently downgrade a native
failure to PowerShell: they return the native error unless the subsystem's
rollback switch was set.

Fallback to legacy happens only for an unsupported native environment:

- **Capture:** `GeometryUnknown` or `BackendUnavailable` from the native
  runtime, with no `SYSCITY_WINDOWS_CAPTURE` pin. Within the native provider
  ladder, when no backend is pinned, a provider that fails at runtime falls
  through to the next probed-available backend (WGC → DXGI → GDI). A forced
  backend, oversized frame, bad region or any other capture failure is
  returned, not downgraded.
- **UIA:** missing runtime, `NoDisplay`, `UnsupportedPlatform`, or unavailable
  physical display geometry. A missing or failing `syscity-uia-worker`
  process reports native UIA unavailable; it is not retried through
  PowerShell. Stale tokens, missing targets and unsupported patterns are
  refused, not retried through PowerShell.
- **Input:** no automatic fallback at all.
- **Window management, clipboard, notifications:** no automatic native-to-legacy
  fallback; the legacy tool path is selected only by its explicit switch.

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
geometry, PNG encoder), `platform_windows/win32_capture.rs` (WGC and DXGI
providers) and `platform_windows/win32.rs` (GDI provider, display/DPI probes
and cursor helpers).

- **Backend ladder.** The service orders providers WGC → DXGI → GDI and probes
  each provider for availability. A forced `SYSCITY_WINDOWS_CAPTURE=wgc`,
  `dxgi` or `gdi` must probe available and is a hard requirement: an
  unavailable pin fails with `backend unavailable`, and a runtime failure
  returns that backend's error rather than silently substituting another.
  Without a pin, a provider that fails at runtime falls through to the next
  probed-available backend in ladder order; if all fail, the last error is
  returned. `provider_diagnostics()` reports each backend's probe status for
  diagnostics.
- **WGC semantics.** The WGC provider checks `GraphicsCaptureSession::IsSupported`
  (after WinRT initialization), creates a BGRA8 `Direct3D11CaptureFramePool`
  and a `GraphicsCaptureSession` for each physical monitor tile, waits up to
  1500 ms for a frame, and reads the frame's D3D11 texture back through a
  staging texture. Tiles are composited with the pure tiling helpers into the
  requested region. Each capture session is started for one frame and torn
  down; there is no persisted capture session, dirty-rect stream or continuous
  frame source yet.
- **DXGI semantics.** The DXGI provider enumerates desktop-attached DXGI
  outputs, matches each display tile's monitor, creates a D3D11 device on the
  output's adapter and calls `DuplicateOutput`. It refuses rotated outputs
  (`DXGI_MODE_ROTATION_IDENTITY` only) rather than returning unrotated pixels,
  acquires frames in 250 ms slices up to a 1500 ms deadline, reads the
  texture through a staging texture (or maps the system-memory desktop surface
  when the frame is already in system memory), and always calls `ReleaseFrame`.
  Desktop Duplication does not include the software cursor (see Cursor).
- **GDI semantics.** `BitBlt(SRCCOPY | CAPTUREBLT)` copies the real screen
  pixels for the requested virtual-desktop region. It preserves occlusion:
  covered windows show what is actually on screen. Window capture takes the
  window's current screen rectangle and captures the screen there; it does
  not use `PrintWindow` or compositor-side replacement pixels. A minimized or
  hidden window is refused and must be restored and re-observed explicitly.
- **Cursor.** Cursor inclusion is opt-in (`include_cursor`, default off, which
  matches existing screenshot behavior and avoids surprising pixel diffs).
  WGC asks the capture session to include the cursor
  (`SetIsCursorCaptureEnabled`); if that toggle is unavailable it logs a
  diagnostic and leaves `included` false. DXGI never composites the software
  cursor and reports `included: false` even when requested, while still
  reporting cursor position/visibility metadata when known. The GDI provider
  reads `GetCursorInfo` / `GetIconInfo` and composites the cursor with
  `DrawIconEx`. Metadata records whether it was included, whether its position
  was known, its position and visibility.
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
`key`, multiple keys via `hotkey`). Window management actions use native Win32
by default as described in [Window management, clipboard and
notifications](#window-management-clipboard-and-notifications); they still do
not fall back to input injection on failure.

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

## Window management, clipboard and notifications

These tools live under `platform_tools/windows/` (`desktop_control.rs`,
`clipboard.rs`, `notification.rs`) and call the native Win32 helpers in
`platform_windows/win32.rs` on blocking worker threads. Pure formatting,
matching, UTF-16 truncation and window-list helpers live in
`platform_windows/win32_text.rs` and are unit-tested on every host. The
existing tool names, action enums, schemas, argument validation messages,
result prefixes and structured `data` payloads are preserved. The
desktop-control DESKTOP target lock, native input preflight/evidence paths
and all legacy PowerShell match arms remain; native window actions do not
bypass the target lock, and native failures are returned rather than
retried through PowerShell unless the corresponding rollback switch is set.

### Window management

Native Windows window actions run by default
(`SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0` restores the legacy PowerShell
implementations):

- **Targeting.** A window is matched by case-insensitive substring against
  the title of the first visible, unowned top-level window in z-order, which
  mirrors the legacy `Get-Process` `MainWindowTitle` lookup. PowerShell
  `-like` wildcard metacharacters (`*`, `?`, `[`) are matched literally and
  are a documented difference. Each operation resolves the
  `HWND + PID + process creation time` identity and re-verifies it before
  touching the handle; a changed/disappeared window fails closed with
  `Window not found` or `window identity changed or disappeared`.
- **`inspect`.** Reads `GetForegroundWindow`, its title, PID and process
  image name (the legacy three-line `Window: … / PID: … / Process: …`
  summary; `.exe` is stripped from the process name).
- **`list_windows`.** Enumerates up to 4096 top-level windows, skips
  whitespace-only titles and windows whose `GetWindowRect` fails, and emits
  the legacy `|||`-separated lines with `|` stripped from titles. Bounds are
  physical outer rectangles; focused is whether the window is the foreground
  window; minimized/maximized come from `IsIconic`/`IsZoomed`. Per-monitor-v2
  DPI awareness is required.
- **`activate_window`.** Calls `ShowWindowAsync(SW_SHOWNORMAL)` and then
  `SetForegroundWindow`, retrying through `AttachThreadInput` to the current
  foreground thread (detached by RAII). Windows' foreground lock can still
  refuse the request; that is reported as `Activate failed` rather than
  claimed as success. `ShowWindowAsync` returning zero is treated as the
  documented "previously hidden" result, not as a failure.
- **`minimize_window` / `maximize_window`.** Call
  `ShowWindowAsync(SW_MINIMIZE)` / `ShowWindowAsync(SW_MAXIMIZE)` after
  identity verification.
- **`get_window_geometry`, `move_window`, `resize_window`.** Return/use
  `GetWindowRect` and `SetWindowPos` (`SWP_NOSIZE` for move, `SWP_NOMOVE` for
  resize). Per-monitor-v2 DPI awareness must be active; negative resize
  dimensions and out-of-range 32-bit coordinates are rejected, matching the
  legacy validation messages.
- **`close_window`.** Opens the verified process with
  `PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION`,
  verifies the process creation time still matches the window identity,
  re-verifies the window, posts `WM_CLOSE`, and waits 500 ms for process exit.
  If the process is still alive it calls `TerminateProcess` and waits up to
  2000 ms, failing if the process does not exit. A recycled PID fails the
  generation check instead of terminating an unrelated process.

Geometry-bearing actions require an active Per-Monitor-V2 context; ambiguity
or failure is surfaced as the action's legacy error prefix.

### Clipboard and notifications

- **Clipboard (`windows_clipboard`).** Native `CF_UNICODETEXT` read and write
  by default; `SYSCITY_WINDOWS_NATIVE_CLIPBOARD=0` selects the legacy
  PowerShell path. Opening the clipboard retries up to 20 times at 10 ms
  intervals; all open/lock/unlock/free steps are balanced by RAII guards and
  failures are returned or logged. Writing uses a hidden owner window because
  `OpenClipboard(NULL)` plus `EmptyClipboard` clears the owner and makes
  `SetClipboardData` fail. Only Unicode text is supported (no images or HTML).
  Read trims surrounding whitespace, maps empty/unavailable text to `[EMPTY]`,
  previews the first 200 characters and reports the normalized UTF-8 byte
  length in the legacy `length` field (the output still uses the legacy
  `(N chars)` wording); write returns the legacy `Clipboard set (N chars)`
  result with `text.len()` bytes. Reads and writes run
  under a 5-second tool timeout and keep the legacy `Get-Clipboard failed:` /
  `Set-Clipboard failed:` error prefixes. The clipboard remains a separate
  explicit tool and is not part of the native input transaction.
- **Notifications (`windows_notification`).** Native `Shell_NotifyIconW` tray
  balloon on a hidden owner window by default; the legacy PowerShell
  `NotifyIcon.ShowBalloonTip` path remains behind
  `SYSCITY_WINDOWS_NATIVE_NOTIFICATION=0`. The balloon uses the system
  information icon, `NIIF_INFO`, a 5000 ms timeout, a 200 ms display wait and
  RAII removal/destruction of the icon, hidden window and window class. Title
  and message are copied into the fixed shell fields and truncated without
  splitting a surrogate pair to 63 and 255 UTF-16 code units respectively.
  This is the classic tray balloon/NotifyIcon path, not a WinRT toast or
  Action Center notification. `listen` is unsupported and returns an error;
  there is no notification listener. The legacy success/error result and
  `{action, success, output}` data shape are preserved, with a 15-second tool
  timeout.

## UI Automation and semantic actions

`platform_windows/uia.rs` contains the look model, pattern authority and
client; `uia_worker.rs` holds framing, request lifecycle, the client protocol
and the process transport; `win32.rs` hosts the COM implementation; the
`src/bin/syscity-uia-worker.rs` binary target is the worker entry point.

### Worker model

- Native UIA defaults to a **separate `syscity-uia-worker` process** launched
  with stdin/stdout pipes (and `CREATE_NO_WINDOW` on Windows). The worker is
  resolved from `SYSCITY_WINDOWS_UIA_WORKER`, otherwise from
  `syscity-uia-worker.exe` next to the running executable (or in its parent
  target directory when running from Cargo's `deps` directory). Release
  desktop installers stage the signed worker as a Tauri sidecar next to
  `syscity-desktop.exe`; in a source checkout build the `syscity-uia-worker`
  binary first (see above). If the binary is not present, the runtime still
  constructs, logs a warning, and native UIA calls report unavailable until
  the worker is supplied; the missing binary is not silently replaced with
  PowerShell or the in-process fallback.
- Read, call and ping requests carry a request ID and generation; the client
  tracks deadlines (5-second default) and emits `Cancel` for expired/timed-out
  requests. The framed protocol is a 4-byte big-endian length prefix followed
  by JSON; frames are capped at 32 MiB and pending requests at 64. One worker
  process is kept alive across requests; a process-wide round-trip lock
  serializes pipe access, a background reader decodes stdout frames, and
  stderr is inherited for diagnostics. Inside the worker, a stdin reader
  thread decodes request frames, records `Cancel` request IDs in a shared
  cancellation set without producing a response, and queues every other
  request to an MTA worker thread; responses are written in order and COM is
  uninitialized on exit.
- Transport timeouts, pipe/crash failures and malformed or mismatched protocol
  frames mark the request failed and discard the worker process (terminating
  and reaping it); the next round trip launches a fresh process. Worker-
  reported backend failures also mark the request failed; the runtime then
  restarts the worker protocol, advancing the generation and invalidating
  pending requests and looks (a still-healthy process may be reused for the
  next generation). Late responses from an older generation or a mismatched
  request ID/kind are rejected.
- A request already in a mutating COM call never becomes a blind replay:
  failures report `mutation_may_have_occurred` / uncertain delivery. Old
  worker generations cannot resolve old looks.
- `SYSCITY_WINDOWS_UIA_INPROCESS=1` selects the explicit limited fallback that
  runs `IUIAutomation` on an in-process MTA thread using the same framed
  protocol. It logs a warning at runtime creation and keeps COM off the Tokio
  runtime, but a hard COM hang is bounded only by the worker deadline and
  instance drop rather than process termination. It is off by default and is
  not the PowerShell rollback (`SYSCITY_WINDOWS_NATIVE_UIA=0`).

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

The legacy PowerShell tools remain available for rollback:

- **Screenshot:** `System.Drawing.CopyFromScreen` via PowerShell. It has no
  DPI contract, multi-display negative-origin support, DWM-aware capture,
  cursor compositing or native metadata. `SYSCITY_WINDOWS_NATIVE_CAPTURE=0`
  selects it; native capture may downgrade to it only for an unsupported
  desktop when no backend is pinned.
- **Desktop control:** `SendKeys.SendWait` and legacy `mouse_event` for
  pointer/keyboard actions are selected by `SYSCITY_WINDOWS_NATIVE_INPUT=0`.
  Window inspection, listing, activation, close, geometry, move, resize,
  minimize and maximize use native Win32 by default and keep their legacy
  PowerShell implementations behind `SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT=0`.
  Window management is not routed through `SendInput` or the native input
  transaction.
- **Accessibility:** PowerShell + `UIAutomationClient`, path-based child
  index traversal and actions. `SYSCITY_WINDOWS_NATIVE_UIA=0` selects it.
  `SYSCITY_WINDOWS_UIA_INPROCESS=1` only switches native UIA from the worker
  process to the limited in-process MTA thread.
- **Clipboard and notifications:** native Win32 `CF_UNICODETEXT` and
  `Shell_NotifyIconW` are the defaults; `SYSCITY_WINDOWS_NATIVE_CLIPBOARD=0`
  and `SYSCITY_WINDOWS_NATIVE_NOTIFICATION=0` select the legacy PowerShell
  paths. Clipboard is not part of the native action transaction, and
  notification `listen` is unsupported on either path.
- **Generic PowerShell:** remains an explicit tool with its own capability
  boundary; it is not the backing implementation of native capture, input,
  UIA, window management, clipboard or notifications.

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
cargo check -p syscity-computer --target x86_64-pc-windows-gnu --bins --tests
cargo clippy -p syscity-computer --target x86_64-pc-windows-gnu -- -D warnings
```

`cargo clippy --all-features --target x86_64-pc-windows-gnu` is not the
supported cross check here because the `ort-sys` feature requires Windows
prebuilt binaries that are not available in this checkout; the plain Windows
target checks the Win32 code and the `syscity-uia-worker` binary without that
feature.

Unit tests cover virtual-desktop negative origins, mixed DPI and scale
comparison, capture tile planning/compositing, the fake WGC → DXGI → GDI ladder
and forced-backend behavior, pixel/freshness rules, literal UTF-16 text and
key/hotkey parsing, wheel detents, button pairing, partial/unknown sends,
cleanup ordering and blocking, framed worker generation/request-id/deadline/
late-reply validation, process-transport launch/restart/cleanup through a fake
launcher, worker binary discovery, look eviction, protected controls, pattern
authority, readback failure, preflight refusal codes, epoch invalidation,
batch `not_run`, checkpoint state, native window command validation and legacy
line/prefix formatting, clipboard read/write result shaping and notification
UTF-16 truncation/result shaping. The legacy PowerShell script tests remain
for the rollback path.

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
reports display count, awareness, input desktop and permission. The Windows CI
job runs this probe with `SYSCITY_REQUIRE_LIVE_WINDOWS=1`, which turns any skip
into a failure, and verifies the sidecar configuration and worker build first.

The CI job also runs the ignored controlled WinForms fixture test:

```powershell
cargo test -p syscity-computer --all-features --test windows_fixture_live -- --ignored --nocapture --test-threads=1
```

It launches `tests/fixtures/windows_fixture.ps1`, then exercises native capture
+ `screenshot_fresh`, out-of-process UIA tree read/Press/Toggle/SetValue,
protected password refusal, real `SendInput` click/type/drag, native clipboard
roundtrip, window move/resize/geometry, minimize/maximize/activate state,
secondary-window activate/close, and killing/restarting
`syscity-uia-worker.exe` before issuing a fresh UIA Press. The full
scenario-to-test map is in
[computer-use-test-matrix.md](computer-use-test-matrix.md). Hosted-runner
limits (single display/DPI, no secure desktop or lock screen, no release
signing secrets) keep the multi-display/DPI/UIPI matrix below manual.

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
- Capture with WGC, DXGI and GDI selected individually and through the ladder;
  forced-backend failure, cursor inclusion (including DXGI's non-composited
  cursor metadata), multi-monitor tiles and rotated-output refusal.
- Native window list/inspect/activate/close/geometry/move/resize/minimize/
  maximize and their legacy switches; clipboard Unicode read/write and empty
  marker; tray balloon send, truncation and `listen` refusal; worker binary
  present/missing, forced kill and restart.
- Checkpoint/resume after a pending cleanup or mid-batch stop, and
  verification settling after partial/uncertain deliveries.

### Gaps in this build

- **The macOS arm64 development host cannot run Windows code.** Windows CI
  covers the interactive desktop probe and the controlled WinForms fixture
  (capture/freshness, UIA tree/Press/protected refusal, SendInput click/type/
  drag and worker kill/restart); mixed-DPI/multi-monitor, UIPI/secure desktop,
  lock/cleanup, clipboard/notification and checkpoint/resume remain on the
  manual Windows 10/11 VM matrix above.
- **Capture has no continuous frame stream.** WGC and DXGI are implemented as
  real per-capture providers in the WGC → DXGI → GDI ladder, but each request
  opens per-monitor capture sessions/duplication and tears them down. There is
  no dirty-rect or continuous frame stream for `PerceptionHub` yet. DXGI
  refuses rotated outputs and does not composite the software cursor; WGC
  cursor inclusion depends on `SetIsCursorCaptureEnabled` being supported.
- **The UIA worker is bundled in release installers but must be built for
  source runs.** The Windows release pipeline builds `syscity-uia-worker.exe`,
  Authenticode-signs it and packages it as a Tauri sidecar beside
  `syscity-desktop.exe`; development/source runs must build it and put it next
  to the gateway executable or set `SYSCITY_WINDOWS_UIA_WORKER`, otherwise
  native UIA calls report unavailable. CI builds and runs the worker for the
  live probe and fixture tests, including a forced kill/restart with a fresh
  token; full concurrent/partial mutation and generation edge cases remain on
  the manual matrix. `SYSCITY_WINDOWS_UIA_INPROCESS=1` remains the limited
  in-process MTA fallback without process-kill isolation.
- **Native window/clipboard/notification behavior has known platform limits.**
  Window selection mirrors visible, unowned top-level `MainWindowTitle`
  lookup, not PowerShell `-like` wildcards; list is capped at 4096 and skips
  unreadable rectangles; coordinate actions require Per-Monitor-V2 DPI;
  activation can still be refused by the Windows foreground lock; close
  force-terminates the verified process after 500 ms if `WM_CLOSE` has not
  exited. Clipboard supports Unicode text only (no images/HTML) and trims
  surrounding whitespace. Notifications are tray balloons with 63/255 UTF-16
  code-unit limits, not toasts or Action Center entries; notification
  listening is unsupported. Native failures do not silently fall back to
  PowerShell unless the explicit rollback switch is set.
- **IME composition is not driven or verified.** Literal Unicode/key
  injection is supported; composed IME results depend on the target and must
  be verified by read-back. The native paths make no IME composition claims.
- **The NOCA sidecar is only a documented contingency.** No sidecar client,
  process supervision, TLS provisioning or licensing bundle is checked in.
