# Linux Computer Use

This document describes the Linux desktop-control backend in `crates/syscity-computer`:
what runs natively, what the legacy CLI fallback is, how Wayland differs, how
AT-SPI semantic actions work, and what safety properties the input and preflight
paths enforce.

The short version:

- **X11 is native by default.** Geometry, screenshots, pointer/keyboard input,
  window identity, hit testing, window management and preflight use persistent
  `x11rb` connections (RandR, XFixes, XTest, EWMH) instead of spawning
  `scrot`/`xdotool`/`wmctrl` per action.
- **AT-SPI uses one persistent worker.** A long-lived `python3`/PyGObject worker
  speaks newline-delimited JSON and provides semantic actions, bounded looks,
  protected-control redaction and readback. Every read does not start Python.
- **Wayland is an honest capability report.** Generic Wayland exposes no
  cross-application bounds, stacking, focus or input-injection protocol. Each
  capability is reported as `available(backend)` or `unavailable(reason)`;
  unavailable capabilities fail with that reason instead of returning empty
  trees or faking window activation. There is no native Wayland capture/input
  backend in this release.
- **Legacy CLI paths remain available**, labelled `backend=legacy_cli`, behind
  environment switches for compatibility and troubleshooting.

## Quick start (X11)

1. Install the desktop prerequisites (for AT-SPI semantic actions):

   ```bash
   # Debian / Ubuntu
   sudo apt-get install -y python3 python3-gi gir1.2-atspi-2.0 at-spi2-core
   # Fedora
   sudo dnf install -y python3 python3-gobject at-spi2-core
   # Arch
   sudo pacman -S --needed python python-gobject at-spi2-core
   ```

   `at-spi2-core` provides the accessibility bus (`at-spi-bus-launcher`) and
   the `Atspi-2.0` typelib; `python3-gi` provides the PyGObject bindings.
   No extra build-time development package is required by the Rust crate for
   X11/AT-SPI: the X11 wire protocol is implemented by `x11rb`, and AT-SPI is
   spoken to the system `python3`, not linked into the binary.

2. Run the agent inside the desktop session so it inherits `DISPLAY`,
   `DBUS_SESSION_BUS_ADDRESS`, and (on Wayland desktops) `WAYLAND_DISPLAY`.
   Do not synthesize `DBUS_SESSION_BUS_ADDRESS` from another user's bus.

3. The native path is selected automatically on Linux X11. Diagnostics returned
   by X11 tools carry `backend: "x11_native"` (or `backend: "legacy_cli"` when a
   fallback ran) plus native connection facts: `connected`, `randr`, `xfixes`,
   `xtest`, `ewmh`, `input_ready`, `session_generation`, `error`.

## X11 vs Wayland support matrix

| Capability | Linux X11 | Linux Wayland |
|---|---|---|
| Display geometry | Native RandR; primary-relative logical coordinates, including displays at negative origins | `unavailable` — no cross-application scale/bounds protocol; coordinate space unknown |
| Screenshot | Native full-root capture, crop to desktop/region, optional XFixes cursor composite, PNG/JPEG preserving the `Screenshot` payload | Optional external CLI tool (`grim` only when the compositor advertises `zwlr_screencopy_manager_v1`, else `spectacle`/`gnome-screenshot`); each tool is a separate capability probe |
| Pointer / click / drag / scroll | Native XTest with `XSync` and pointer readback; wheel buttons 4/5/7/6 bounded to 4,999 units; bounded interpolation for long moves | Optional `ydotool` when the daemon socket and `/dev/uinput` are usable; otherwise `unavailable` with the exact missing condition |
| Keyboard / text | Native XTest; text is validated against the current X11 keymap and rejected before dispatch if any character cannot be mapped | Optional `ydotool`, or `wtype` only when `zwp_virtual_keyboard_manager_v1` is advertised |
| Clipboard | Legacy `xclip` tool | Optional `wl-copy` / `wl-paste` |
| Window identity and state | Native EWMH observation: window XID, PID, `/proc/<pid>/stat` process generation when readable, bounds, mapped/minimized/modal state, active window and input focus; window list and geometry use the same native EWMH path | `unavailable` — no cross-application window enumeration or management protocol |
| Window management (activate/minimize/maximize/close/move/resize) | Native EWMH client messages (`_NET_ACTIVE_WINDOW`, `_NET_CLOSE_WINDOW`, `WM_CHANGE_STATE`, `_NET_WM_STATE`) and `ConfigureWindow` for move/resize, with native preflight, observation binding, target lease, `ActionEvidence`, and fail-closed capability checks (`provider_unavailable`, `ewmh_unavailable`, `window_unmanaged`, `window_not_mapped`, `window_missing`, `window_ambiguous`); legacy `xdotool`/`wmctrl` only with `SYSCITY_LINUX_NATIVE_X11=0` | `unavailable` — no native portal/wlroots backend is shipped; capabilities fail closed with structured reasons and synthetic `Alt+Tab` cycling is refused rather than faked |
| Hit testing / occlusion | Native EWMH stacking-order hit test with named occluder when an EWMH client covers the point | `unavailable`; preflight fails closed when a proof is required |
| Active app / app at point | Native from EWMH active window and client list; `Unknown`/`None` when the desktop does not expose EWMH, which makes allow-list checks fail closed | `unavailable` |
| Semantic UI tree and AX actions | Persistent AT-SPI worker: exact roots, immutable looks, action/interface-driven capabilities, protected redaction, mutation readback | AT-SPI is a D-Bus bus and can be read under Wayland, but semantic mutations still require the worker prerequisites; observation/root selection is limited to what AT-SPI exposes |
| Observation binding / preflight | Native binding with backend, session generation, display geometry, active/focus facts and mutation epoch | Capability report only; preflight refuses with `provider_unavailable` when enforced |

Wayland external CLI capabilities can be turned off entirely so that the adapter
reports everything as unavailable with an explicit reason:

```bash
SYSCITY_LINUX_WAYLAND_CLI=0
```

The external CLI path is enabled by default to avoid breaking existing scripts
while no native Wayland backend qualifies; `SYSCITY_LINUX_WAYLAND_CLI=1`
explicitly selects it. Only these external capabilities are gated by the
switch; window management, enumeration, geometry, active app, hit testing and
the observation provider are always unavailable on generic Wayland.

## Environment switches

| Switch | Default | Effect |
|---|---|---|
| `SYSCITY_LINUX_NATIVE_X11=0` (also `false`/`no`/`off`) | enabled | Forces the legacy X11 CLI path. Preflight is skipped with a warning, every tool result is labelled `backend=legacy_cli`, and `observation_binding` is `None`. |
| `SYSCITY_LINUX_NATIVE_ATSPI=0` (also `false`/`no`/`off`) | enabled | Uses the legacy per-read `python3` + `pyatspi` reader instead of the persistent worker. Semantic AX actions are refused; the fallback tree cannot claim a complete native provider. |
| `SYSCITY_LINUX_NATIVE_PREFLIGHT=0` (also `false`/`no`/`off`) | enforced | Diagnostics-only mode: refusals are logged with code/recovery/diagnostics and the action proceeds. **Troubleshooting only; do not use in production.** |
| `SYSCITY_LINUX_WAYLAND_CLI=0` (also `false`/`no`/`off`) | enabled | Disables all external Wayland CLI tools; every CLI-backed capability reports `unavailable` with the switch named as the reason. `=1` explicitly opts in. |

When the native X11 switch is enabled (the default), an unavailable native
backend is **not** a fallback signal: input, window management, geometry,
window-title waits and the native AT-SPI reader fail closed with structured
`provider_unavailable` refusal data and `ActionEvidence`. The intentional
exception is screenshot capture, which retains its legacy CLI order and labels
the result `backend=legacy_cli` with a `fallback_reason`. Legacy `xdotool`,
`wmctrl` and `pyatspi` paths are reached only by explicitly setting
`SYSCITY_LINUX_NATIVE_X11=0` (or `SYSCITY_LINUX_NATIVE_ATSPI=0` for the legacy
reader); clipboard actions keep using the legacy `xclip` / `wl-clipboard`
tools. XTest, AT-SPI and legacy CLI are never silently mixed for one action.

## Native X11 details

### Geometry and coordinates

RandR outputs, CRTCs and modes are read over the persistent connection. Logical
desktop coordinates are made primary-relative: the primary output's origin maps
to `(0, 0)`, and a secondary display placed to the left/top of the primary keeps
its negative origin instead of being clamped. The primary scale is derived from
the mode versus CRTC size. Capture requests convert desktop coordinates back to
raw root coordinates before cropping the full-root image, so a negative-origin
display still captures the right pixels. The display id is `x11:display:<name>`.

### Capture

The capture path reads the root ZPixmap directly, supports 24- and 32-bit depth,
crops to the requested region, and encodes PNG/JPEG with the same `Screenshot`
fields the rest of syscity consumes. When requested, the XFixes cursor image is
composited at its real root position; a cursor outside the crop still reports
its true desktop position. The legacy capture order (`maim`, `import`,
`gnome-screenshot`, `flameshot`) is used only when the native backend is
unavailable or explicitly disabled, and carries the reason and
`backend=legacy_cli`.

### Window identity and hit testing

Roots are `x11:window:<xid>` (opaque, never guessed from a title) or
`x11:display:<name>`. For a window XID, the native layer reads EWMH client
window identity and the `_NET_WM_PID` property; when `/proc/<pid>/stat` is
readable the process start time becomes a stable process generation, so PID
reuse cannot make a new process inherit an old window's identity. Window state
includes mapped/minimized/modal flags, bounds, active window and X input focus.
Hit testing uses EWMH stacking order to find the topmost client under a point
and can name it as an occluder. If the server does not advertise EWMH or no
client matches, the result is `Unknown` rather than an invented occluder.

### Window management (EWMH)

Window listing, geometry, and mutations run on the same native X11 connection
when `SYSCITY_LINUX_NATIVE_X11` is enabled (the default):

- Activation sends `_NET_ACTIVE_WINDOW`; a minimized/unmapped target is mapped
  first. Close sends `_NET_CLOSE_WINDOW`; minimize sends `WM_CHANGE_STATE`;
  maximize sends `_NET_WM_STATE` (`max_vert` + `max_horz`); move and resize use
  `ConfigureWindow` with validated root coordinates and positive dimensions.
- Every mutation follows the shared native preflight/observation contract:
  capabilities are read from the window manager's supported EWMH atoms and
  `_NET_SUPPORTED`; the target is resolved from a complete `_NET_CLIENT_LIST_STACKING`
  (window id or exact title/app match, ambiguous matches refused); override-redirect
  or unmanaged windows are refused (`window_unmanaged`); minimized/unmapped targets
  are refused except for activation (`window_not_mapped`); capability gaps return
  `ewmh_unavailable` or `provider_unavailable` instead of issuing a guessed
  message.
- Mutations take the process-wide desktop `TargetLocks` lease, carry
  `ActionEvidence` with `Refused`/`NotDelivered`/`Safe` on refusal, and record the
  backend, action, capabilities and diagnostics in structured data. Scope
  allow-list checks resolve the window's owning app through native EWMH
  observation (`window_app`), so a window action is refused unless its owning app
  passes `[computer] allow_apps` or the adapter cannot place it (fail closed).
- Legacy `xdotool`/`wmctrl` window management runs only when
  `SYSCITY_LINUX_NATIVE_X11=0`; it is labelled `backend=legacy_cli` and is never
  used as a silent fallback when the native path fails or EWMH is unavailable.

### Input and the held-input ledger

- Every event is followed by `XSync`; pointer motion is read back after dispatch.
- Long pointer moves are interpolated into bounded steps (at most 64 steps,
  at most 24 screen points per step, 16 ms between steps) rather than jumping in
  one event.
- Desktop coordinates are inverse-transformed to raw root coordinates before
  XTest dispatch.
- Wheel input maps to buttons 4/5 (vertical) and 7/6 (horizontal) and is capped
  at 4,999 units per action, checked before the first event.
- Typed text is mapped against the **current** X11 keyboard map. If any
  character (for example, an unsupported Unicode codepoint) has no keymap
  mapping, the action is refused before *any* event is sent; there is no partial
  typing of an unmappable string.
- Mouse buttons, non-modifier keys and modifier keys that are pressed are
  recorded in a `HeldInputLedger` owned by the backend/owner that pressed them.

Cleanup is exact and owner-bound:

1. Release mouse buttons that are held.
2. Release held non-modifier keys.
3. Release held modifiers in reverse press order.

The cleanup call must present the original owner; an owner mismatch is refused
and leaves the ledger untouched. A successful cleanup is verified and reports
whether anything remained. If cleanup fails or is incomplete, the ledger entries
are kept, `input_ready` stays `false`, pending cleanup is recorded, and the
desktop lock lease is retained so the next session can finish cleanup. Because
preflight and new input consult `input_ready`, no new action can interleave with
a key or button the desktop still believes is held. `cleanup_input` on the
adapter performs the native cleanup through the shared desktop lease; cleanup
results include owner, verified, remaining counts and per-class release counts
in action evidence/data. The legacy X11 CLI has no ledger, so `cleanup_input`
reports that it cannot verify held state rather than claiming success.

## AT-SPI semantic worker

### Prerequisites and permissions

The worker requires:

- `python3` on `PATH`;
- PyGObject (`import gi`) with the `Atspi-2.0` typelib importable
  (`gi.require_version("Atspi", "2.0")`);
- `DBUS_SESSION_BUS_ADDRESS` set to the current user's session bus;
- `DISPLAY` or `WAYLAND_DISPLAY` set;
- an accessibility bus that exposes registry desktop 0, with at least one
  accessible application;
- desktop accessibility enabled (for GNOME, `org.gnome.desktop.interface
  toolkit-accessibility true` and the AT-SPI bus enabled; applications using
  GTK/Qt/Chromium must expose their accessibility trees).

If any prerequisite is missing, the provider reports readiness reasons and
refuses semantic actions. It does not silently fall back to XTest, coordinates
or synthesized keys. Enable the desktop's assistive-technology bus if the
handshake fails even though the packages are installed; a headless/SSH session
without a session bus or desktop will be reported as unready.

### Worker lifecycle and roots

One persistent worker process per process/host handshake owns native AT-SPI
objects and exposes bounded raw summaries by opaque token. A worker restart or
session-bus change bumps the provider generation and invalidates every token
and look issued before it. The worker's repository state is bounded (traversal
depth/node budgets); a truncated read is marked `truncated` instead of being
presented as complete.

Application roots are selected by exact criteria only — PID, process generation,
AT-SPI accessible id, window token, or exact application name. All present
criteria must match, and at least one must be present. There is deliberately no
"active app", "focused app" or substring/fuzzy title selector: a click aimed at
application A must never land in application B because B happened to be in
front. When no exact root matches, the provider refuses instead of guessing.

### Looks, actions, protected controls and readback

- At most 8 immutable looks are retained at once. Each look binds the provider
  generation, worker slot, element token and action index; a look whose binding
  no longer matches is refused.
- Action capabilities are derived from the AT-SPI actions and interfaces the
  node actually advertises (Action, EditableText, Value, Component), never from
  role-name inference. Unknown or ambiguous actions are not advertised.
- Moving focus / activation / text setting uses AT-SPI semantic calls (for
  example `EditableText.SetTextContents`, `Value.SetCurrentValue`,
  `Component.GrabFocus`, or a named action) — never pixel coordinates or
  XTest.
- Password/protected controls (AT-SPI protected state, password/secure roles or
  sensitive attributes) are redacted at the provider: their value is never
  returned as text, and mutation attempts are refused with `protected_control`.
  The session's sensitive-UI detector independently treats `protected` nodes as
  sensitive, so both layers fail closed.
- Every mutation reports started/returned/accepted stages and attempts readback.
  A timeout after dispatch is reported as `DeliveryUncertain` and is **not**
  automatically retried. If delivery was accepted but readback fails or is
  unreadable, the result is unverified/partial rather than success.
- Diagnostics include `backend`, `generation`, `protected_count` and
  `truncated`. With `SYSCITY_LINUX_NATIVE_ATSPI=0`, the legacy reader may be
  used as a fallback for reading, labelled with its backend, and cannot claim a
  complete native tree or perform semantic AX actions. When the native AT-SPI
  path is enabled but the native X11 observation backend is unavailable, reads
  fail closed with a structured `provider_unavailable` error rather than
  silently using the legacy reader.

## Preflight, observation bindings and upper layers

On X11 the adapter implements the shared `ComputerAdapter` observation and
safety contract:

- `observation_binding()` returns the native backend, session generation,
  display geometry and observation sequence; `mutation_epoch()` tracks
  successful mutations.
- `preflight(request)` re-observes the live desktop and evaluates the action
  against the binding. Stable refusal codes are:
  `stale_observation`, `display_changed`, `session_reconnected`,
  `window_missing`, `minimized`, `occluded`, `focus_changed`,
  `geometry_changed`, `provider_unavailable`, `text_unmappable`,
  `protected_control`, `allowlist_unresolved`.
- `hit_test`, `active_app` and `application_at` use native EWMH facts, so
  `session/ladder` occlusion checks can produce `Refused(occluded)`, and
  `session/scope` allow-list checks receive real window/PID/process-generation
  identities. When EWMH cannot prove the receiver or occluder, these return
  `Unknown`/`None` and allow-list preflight fails closed instead of matching on
  a title guess.
- Native actions attach structured `ActionEvidence` (delivery disposition, retry
  disposition, rung, effect, recovery, refusal/cleanup details), so the ladder,
  verification and reflection see the same uncertainty semantics as on
  macOS/Windows.
- Background input delivery is not advertised on Linux (`supports_background_input`
  is false): XTest clicks and keystrokes take the foreground, so a session that
  requires background delivery receives an explicit `BackgroundInputUnavailable`
  refusal rather than a foreground action. Semantic AT-SPI actions remain the
  element-targeted rung.
- `RunStore` checkpoints can carry the observation binding, mutation epoch,
  backend label, pending held-input/cleanup summary and a per-step filesystem
  rollback snapshot id. A resume compares the saved binding with a fresh
  observation and never replays an action against a changed
  session/display/window. Older checkpoints without these optional fields still
  load.
- Rollback remains filesystem backup/snapshot restoration only; it does not and
  cannot undo desktop input or application state. `RunStore` checkpoints record
  observation/input facts, not a claim that GUI actions are reversible.

Run state saved in a checkpoint is per-session; stale bindings are reported and
require a fresh observation rather than auto-replaying.

## Headless (Xvfb)

On Linux, `HeadlessComputerAdapter` starts Xvfb and drives a shared
`X11ComputerAdapter` backed by the same native X11 backend, so native
screenshots, XTest input with the held-input ledger, and AT-SPI lookups behave
the same as on a real display. `[computer.headless]` (and the daemon
`--headless-display`) is wired through `AdapterOptions.headless` to
`HeadlessComputerAdapter::with_xvfb_options`: the configured display number
(`display = ":99"`), width, height and depth are passed to Xvfb as
`-screen 0 WIDTHxHEIGHTxDEPTH`, and the shared backend uses the same fixed
geometry. The configured display is exact — if it is already in use, startup
fails with that display named instead of silently picking another one.
Supported depths are 24 and 32 (the native capture path's depths); both config
validators reject malformed display names and other depths before the adapter
is built.

If Xvfb cannot start or the native backend cannot connect, GUI operations
report the specific unavailable reason and the legacy capture fallback stays
reachable. Input, window management, AT-SPI reads, geometry and title waits do
not fall back to legacy CLI there: they return structured `provider_unavailable`
refusals and evidence, so a headless session fails closed while the backend is
absent. Xvfb emits no real desktop session; accessibility trees depend on the
apps launched inside it.

## Remote SSH and OSWorld

`RemoteControlAdapter` (SSH) and `remote/osworld.rs` (HTTP VM service) are
separate transport implementations. They do not reuse the local X11 connection
or local geometry; display geometry and observation facts come from the remote
target's own API or are reported unknown. Local `DISPLAY`/RandR facts must not
be applied to a remote desktop, and remote adapters do not claim native Linux
preflight or X11 input cleanup.

## Live qualification tests

The full scenario-to-test map, including the deterministic contract and
gateway layers, is in [computer-use-test-matrix.md](computer-use-test-matrix.md).

Fake-backed unit tests cover geometry/capture/input/AT-SPI/preflight logic on
every host. Real display behaviour is covered by
`crates/syscity-computer/tests/linux_live.rs`, which probes prerequisites and
prints a loud `SKIP ...` reason whenever a prerequisite is absent — a green run
on a headless macOS host does not mean the Linux desktop stack was exercised.

The Linux `Linux Live Qualification` CI job runs this suite under `xvfb-run` plus `dbus-run-session`
with `at-spi-bus-launcher`, `openbox`, `python3-gi`, `gir1.2-atspi-2.0` and
`gir1.2-gtk-3.0` installed. CI sets `SYSCITY_REQUIRE_LIVE_X11=1` and
`SYSCITY_REQUIRE_LIVE_ATSPI=1`; with those flags a missing prerequisite fails
the test instead of turning into a green skip. The suite launches a controlled
GTK3 fixture (`tests/fixtures/gtk_fixture.py`) and exercises real XTest
click/rename, double/right/middle click, vertical and horizontal wheel, Ctrl+A
hotkey, click/type/drag, AT-SPI tree read/Press/Toggle/SetValue,
protected-control refusal (the fixture must record no `password_changed`
state), AT-SPI worker restart/generation bump and a separate-process cover
window that must be refused as `occluded`.

On a Linux host with a real X11 session:

```bash
DISPLAY=:0 cargo test -p syscity-computer --all-features --test linux_live -- --nocapture
```

For a virtual X server (start an EWMH window manager and AT-SPI bus too so
the GTK fixture controls are registered and stacked):

```bash
Xvfb :99 -screen 0 1280x800x24 +extension RANDR -nolisten tcp &
export DISPLAY=:99
dbus-run-session -- bash -c '
  at-spi-bus-launcher --launch-immediately &
  openbox &
  sleep 1
  SYSCITY_REQUIRE_LIVE_X11=1 SYSCITY_REQUIRE_LIVE_ATSPI=1 \
    cargo test -p syscity-computer --all-features --test linux_live -- --nocapture --test-threads=1
'
```

To require the X11/Xvfb assertions locally, set
`SYSCITY_REQUIRE_LIVE_X11=1`. Inside a Wayland session, export
`WAYLAND_DISPLAY`/`XDG_SESSION_TYPE=wayland` (and optionally
`SYSCITY_REQUIRE_LIVE_WAYLAND=1`) and run the same test file to check the
capability report. AT-SPI live checks require `DBUS_SESSION_BUS_ADDRESS` and a
running accessibility bus with at least one accessible application; otherwise
they skip loudly with the exact missing prerequisite (or fail under
`SYSCITY_REQUIRE_LIVE_ATSPI=1`).

## NOCA sidecar fallback (not shipped)

If live qualification on target distributions shows that the native Rust/X11
and Python/AT-SPI dependencies cannot meet the MSRV/CI/packaging constraints,
or that X11/AT-SPI stability cannot be made reliable in time, the plan's
fallback is to run the NOCA Linux controller (`linux-x11`) as a loopback HTTPS
sidecar and adapt it to `ComputerAdapter`. It is **not enabled or included in
this tree**, and no sidecar switch exists. If that decision is taken, enabling
it requires:

1. Vendoring NOCA `controllers/computer_controller` plus its shared
   `http_auth`/TLS/config/packaging, preserving the NVIDIA Apache-2.0
   `LICENSE`/`NOTICE` and third-party notices.
2. Running it as a local loopback HTTPS service with its own token/CA and
   crash/restart handling, and documenting that its in-memory root/state/look/
   idempotency is lost on restart.
3. Routing only X11 visual/AT-SPI semantics through the sidecar, while keeping
   syscity's Wayland CLI, Linux OS system tools and headless logic separate; the
   controller does not provide clipboard paste or window management, so those
   remain syscity tools with their provenance noted.
4. Mapping the sidecar's facts into syscity's `app_scope`, `sensitive_ui`,
   preflight/`ActionEvidence` and checkpoint fields, with contract/run/verify,
   performance, TLS/token and license acceptance tests on a standalone Linux X11
   VM.

The triggers are: (1) native dependencies/packaging cannot satisfy the target
MSRV/CI/release constraints, (2) the target timetable requires NOCA-level
preflight/AT-SPI semantics quickly and the Python sidecar's operational cost is
acceptable, or (3) native live qualification exposes X11/AT-SPI stability
problems that cannot be fixed reliably.
