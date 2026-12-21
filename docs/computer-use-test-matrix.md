# Computer-use test matrix

This matrix maps computer-use guarantees to the tests that establish them.
It follows the split the project uses: deterministic contract/session tests,
gateway WebSocket journeys, controlled native fixtures where the platform is
available, and manual live qualification when a real permission, display or VM
is required.

A passing fake-backed test proves translation, fail-closed policy and cleanup
logic. It does not prove that a real desktop granted a permission, rendered an
input event or kept the right window focused.

## Layers

| Layer | Location | When it runs | Evidence |
| --- | --- | --- | --- |
| L1 contract / unit | `tests/computer_contract.rs`, `crates/syscity-computer/src/**/tests`, inline tests | every PR CI | fake adapter / injected native backend, no credentials or display |
| L2 gateway WS | `tests/e2e/computer_*_tests.rs`, `tests/e2e/isolation_tests.rs` | portable E2E on Linux PR, Windows PR, and post-merge macOS | real gateway, WebSocket protocol, mock provider, fake adapter |
| L3 controlled fixture | `crates/syscity-computer/tests/linux_live.rs`, `windows_fixture_live.rs` + `tests/fixtures/` | Linux Live Qualification and Windows Live Qualification where available | GTK3 / WinForms fixture writes an independent state file |
| L4 manual / VM | `todo.local.md` | opt-in, real desktop/VM/permissions | manual evidence only |
| L5 OSWorld | `bench/osworld/` | manual or self-hosted smoke/full | official OSWorld evaluator, independent of syscity logs |

Missing prerequisites for an L3 required run must fail (the `SYSCITY_REQUIRE_*`
flags); a silent skip is not evidence.

## Scenario matrix

| Scenario | Invariant | Deterministic coverage | Gateway / fixture coverage | Not established here |
| --- | --- | --- | --- | --- |
| Stale element / snapshot id | Refuse as stale, not not-found; dispatch nothing | `computer_contract::a_stale_id_is_refused_as_stale`, `session::tests::safety::a_stale_observation_is_refused_before_dispatch_and_does_not_advance_epoch` | `computer_play_tests::a_replay_whose_targets_became_ambiguous_is_refused_before_it_moves` | real app evicting a cache after its own mutation |
| Ambiguous label/target | Never pick one of several matches | `computer_contract::an_ambiguous_label_is_refused` | `computer_play_tests` ambiguity refusal | real UI with duplicate labels |
| Disabled control | Refuse before any rung | `computer_contract::a_disabled_control_is_refused_before_dispatch`, `session::tests::delivery::a_disabled_control_is_refused_not_clicked` | — | real disabled widget |
| Explicit semantic action | Use only the accessibility rung; reject unknown verbs and coordinates; expose the same vocabulary to the model tool and WS driver | `session::tests::ladder::a_semantic_action_walks_only_the_accessibility_rung`, `computer_contract::a_semantic_action_uses_only_the_ax_rung`, `computer::driver::tests::a_semantic_action_*`, `tools::computer::tests::semantic_actions_*`, `types::tests::semantic_scroll_parses_all_direction_spellings`, `platform_windows::runtime::semantic_mapping_tests::*`, `platform_linux::atspi::tests::semantic_looks_*`, `platform_macos::ax::tests::native_extended_semantic_actions_map_or_refuse` | Linux GTK Toggle/SetValue and Windows WinForms Toggle/SetValue (plus protected refusal on both); semantic Scroll maps through AT-SPI scroll actions and UIA ScrollPattern and refuses on macOS AX | provider-advertised acceptance for every action on every real desktop |
| Unsupported capability / no fallback | Refuse instead of using another delivery path | `computer_contract::background_undeliverable_actions_are_refused`, `session::tests::delivery::background_delivery_refuses_instead_of_taking_the_foreground` | — | platform driver accepting an unsupported path |
| AX success is not confirmation | Unobserved accessibility success stays unconfirmed | `computer_contract::an_unobserved_ax_success_is_not_confirmed`, `session::tests::verify::an_unchecked_ax_action_is_not_promoted_to_confirmed` | — | real UIA/AT-SPI/AX readback |
| Occlusion / hit test | Positive occluder refuses pointer action; unknown does not pretend clear | `computer_contract::an_intercepted_point_is_refused_with_the_occluder`, `an_unknown_hit_test_does_not_block_the_action`, `a_clear_hit_test_lets_the_action_through`, `session::tests::linux_preflight::a_named_occluder_from_hit_test_refuses_the_pixel_rung` | Linux GTK cover-process occlusion in `live_gtk_fixture_actions_atspi_and_occlusion` | real multi-window stacking on Windows/macOS and mixed DPI |
| Incomplete / truncated tree | A miss in a partial read says re-read, not absent | `computer_contract::a_miss_in_a_partial_tree_is_not_a_miss_in_a_whole_one`, `a_partial_tree_still_resolves_what_it_holds`, `a_partial_tree_refusal_says_to_read_deeper` | — | platform limits on very large trees |
| Step budget / timeout | Exhausted budget is a named refusal; timeout mid-dispatch is uncertain and not retried | `computer_contract::a_spent_budget_is_a_refusal_that_names_the_budget`, `session::tests::safety::a_dispatch_timeout_is_uncertain_and_never_escalates`, `session::tests::delivery::a_spent_budget_during_dispatch_is_an_uncertain_outcome` | `use_loop` fault-injection tests | real slow AX/AT-SPI/UIA calls |
| Uncertain dispatch / partial failure | Stop the ladder/batch, mark unsafe retry, keep held input | `session::tests::safety::an_uncertain_dispatch_error_stops_the_ladder_and_keeps_cleanup_pending`, `use_loop::uncertain_dispatch_stops_batch_without_replay_and_unsafe_retry` | `computer_run_tests` step stream | real partial native event delivery |
| Cancellation and held-input cleanup | Cancel leaves pending cleanup; new input refused until same-owner confirm | `session::tests::safety::a_cancelled_dispatch_leaves_pending_cleanup_and_blocks_the_next_action`, `isolated_cancelled_gesture_stays_blocked_when_cleanup_is_unknown` | `use_loop::resume_pending_cleanup_success_requires_fresh_observation_and_skips_replay` | real key/button physically stuck after connection loss |
| Resume / checkpoint | Resume from next step, no replay, preserve pending posture | `session::tests::safety::cancelled_dispatch_persists_pending_cleanup_and_resume_blocks_until_released`, `use_loop` recovery tests | `computer_resume_tests::an_interrupted_run_is_listed_and_resumes_from_the_next_step` | real gateway process kill and remote VM restart |
| Protected / sensitive controls | Refuse before dispatch; value never reaches prompt/output/diagnostics | `session::tests::native_preflight::provider_protected_target_refuses_before_preflight`, `tree_scanned_sensitive_target_refuses_before_preflight`, `linux_preflight::a_protected_control_is_refused_before_any_rung_is_dispatched`, `perception::a_stable_sensitive_target_is_refused_unless_confirmed`, `computer_contract::a_protected_target_is_refused_without_leaking_its_value` | `computer_safety_tests::protected_target_refusal_does_not_leak_value_over_ws`, GTK protected SetValue leaves `password_changed` absent, Windows fixture protected refusal | every real app's password semantics |
| Typed read-back redaction | Sensitive/masked tree fields are not cropped or read | `session::tests::typed::a_field_the_tree_marks_sensitive_is_not_read`, `what_the_field_read_back_is_never_carried_in_the_verdict` | — | tree-less app whose renderer shows plaintext |
| App allowlist / receiver attribution | Refuse off-list, unattributable or wrong-focus receivers, including fallback rungs | `computer_contract::an_app_off_the_allowlist_is_refused_before_dispatch`, `an_unattributable_coordinate_action_is_still_refused`, `an_allowed_apps_action_is_not_typed_into_another_app`, `an_allowed_apps_action_is_not_clicked_through_another_apps_window`, `session::tests::linux_preflight::allowlist_*` | — | real app identity on all platforms |
| Isolated targets / approval | Isolated effectful work requires approval provenance; refusals do not advance epoch | `session::tests::safety::isolated_effectful_action_without_approval_is_refused_before_preflight`, `isolated_preflight_refusal_blocks_dispatch_without_advancing_epoch`, `local_adapter_does_not_require_isolation_approval`, `remote_ssh_contract::ssh_adapter_builds_commands_handles_stdin_failures_and_timeouts` | fake `ssh` executable verifies destination/port/display argv, clipboard stdin, nonzero exit and connect timeout | real SSH/OSWorld/headless target end to end (manual) |
| Shared desktop authority / concurrency | Two owners cannot interleave input; refusal before dispatch | `authority::tests::two_mutating_owners_do_not_overlap`, `held_input_blocks_until_the_originating_owner_confirms_cleanup`, `session::tests::safety::a_second_session_is_refused_while_the_desktop_authority_is_held` | `isolation_tests` (principal isolation, not desktop authority) | two real agents driving one host concurrently (manual) |
| Worker / generation restart | Restarted worker invalidates old references; fresh look needed | `platform_windows::uia` generation tests, `platform_linux::atspi` readiness/generation tests, `session::tests::native_preflight::observation_binding_is_recorded_and_epoch_advances_only_on_change` | Windows fixture test kills `syscity-uia-worker.exe` then reads/presses again; Linux fixture covers AT-SPI worker handshake | crash of a real accessibility daemon |
| OSWorld official score + infra separation | Only official evaluator scores; infra failures excluded | `bench/osworld/test_sycity_agent.py` (replay/step joins, `summarize`, report metadata, `run.main` fake-upstream orchestration and cleanup) | `bench/osworld/run.py` on a real OSWorld checkout (manual/self-hosted) | benchmark result itself |

## CI execution matrix

Every platform runs the non-E2E unit/integration suite, the
`syscity-computer` crate suite, doc tests, and the portable gateway/WebSocket
E2E suite. Native desktop qualification stays in its own job (or manual layer).

| Job | Unit + integration | `syscity-computer` | Portable E2E | Doc tests | Native qualification |
| --- | --- | --- | --- | --- | --- |
| Linux `Test` | root suite without `e2e::` | default + `vision` | all `e2e_test` except `browser_chat_tests` | yes | `Linux Live Qualification` job |
| Windows `Windows Check` | root suite without `e2e::` | all features | portable subset (see below) | yes | `Windows Live Qualification` job |
| macOS `Test (macOS)` (push to main) | root suite without `e2e::` | all features | portable subset (see below) | yes | manual TCC/desktop qualification |

### Portable E2E subset and dedicated suites

All three platforms run the non-E2E unit/integration suite,
`syscity-computer`, doctests, and the portable gateway/WebSocket E2E suite.
The remaining E2E modules are split into dedicated required steps:

- **Browser** (`browser_chat_tests`) runs as its own step on all three jobs with
  `SYSCITY_REQUIRE_CHROME=1`; a missing Chrome/Chromium fails instead of
  silently skipping.
- **Screen recorder** (`screen_recorder_tests`) runs on all three jobs with
  ffmpeg installed; the ffmpeg/encoding tests are executed with `--ignored`,
  while network-download tests remain opt-in.
- **Windows shell hooks / goal conditions / learning loop** now use the
  platform shell abstraction (`/bin/sh -c` on Unix, `powershell.exe -Command`
  on Windows) and run in Windows CI; hook/goal test commands use portable
  shell helpers.
- **Tool/file/mock/approval/MCP/write-guard/spill** use temporary paths, the
  host command tool (`shell` / `windows_powershell`), platform sentinel
  commands, and `python3`/`python` discovery.

Only tests that genuinely require a real desktop, TCC/Accessibility/Screen
Recording permission, a real calculator application, or the
real-display recording test are excluded from ordinary portable E2E:

- `computer_calculator_tests` — real display and desktop permissions;
- `computer_tests` — platform desktop tools, TCC and real applications;
- `a_recording_captures_a_video_when_the_option_is_on` — real display capture
  and ffmpeg video encoding (the fake-desktop recording wiring still runs).

The portable command still lists `browser_chat_tests` in `--skip` because the
dedicated browser step runs it immediately after; likewise the real desktop
modules remain in platform live qualification.

## Platform live fixture coverage

### Linux (`crates/syscity-computer/tests/linux_live.rs`)

- `live_x11_probe_observes_geometry_and_binding_when_a_display_is_available`
- `live_xvfb_native_adapter_captures_and_exposes_geometry`
- `live_wayland_probe_reports_honest_capabilities_when_available`
- `live_atspi_worker_handshakes_or_reports_skip_reason`
- `live_gtk_fixture_actions_atspi_and_occlusion`
  - GTK fixture state is the oracle for AT-SPI Press/Toggle/SetValue,
    protected SetValue refusal (including no `password_changed`), XTest
    click/rename, double/right/middle click, vertical + horizontal wheel,
    Ctrl+A hotkey, click/type/drag, AT-SPI worker restart/generation bump and
    separate-process occlusion refusal.

CI runs these with `SYSCITY_REQUIRE_LIVE_X11=1` and
`SYSCITY_REQUIRE_LIVE_ATSPI=1` in the Linux Live Qualification job.

### Windows (`crates/syscity-computer/tests/windows_fixture_live.rs`)

- `live_windows_fixture_actions_uia_and_worker_restart`
  - WinForms fixture state is the oracle for capture/fresh capture, UIA Press,
    Toggle and SetValue, protected SetValue refusal (no `password_changed`),
    SendInput click/type/drag, native clipboard roundtrip, move/resize/geometry,
    minimize/maximize/activate state, secondary-window activate/close, and
    worker kill/restart with a fresh Press.
- `platform_windows::runtime::live_windows_desktop_qualification_probe` runs in
  the Windows Live Qualification job with `SYSCITY_REQUIRE_LIVE_WINDOWS=1`.

### macOS

Local permission/capture probes and fixture validation exist in
`platform_macos`; pure Core Graphics input planning/chunk tests (key codes and
modifiers, wheel signs, mouse button event mapping, surrogate-pair-safe
Unicode chunking and invalid chords) run in hosted macOS CI. TCC
revoke/regrant, external/Retina displays, real `CGEventPost` delivery,
occlusion and AX timeout acceptance remain manual items in `todo.local.md` and
require an interactive authorized desktop.

## OSWorld benchmark boundary

- Official OSWorld evaluator owns the score; syscity supplies actions through
  replay or step mode.
- Infrastructure errors (process/start, transport, provider) are reported
  separately and excluded from `success_rate`; no scores means `null`.
- Full benchmark runs are manual/self-hosted, never part of PR CI.
- See `bench/osworld/README.md` for prerequisites, smoke/full commands and
  report fields.

## Manual / opt-in items

The following are deliberately outside the normal PR gate and stay in
`todo.local.md` until performed on the real environment:

- real macOS TCC revoke → deny → regrant → recover, external multi-display and
  Retina matrix;
- real Linux multi-display/negative-origin/scale, Wayland live desktop, server
  loss and full key/hold cleanup;
- real Windows mixed-DPI/multi-display, UIPI/secure desktop, lock, clipboard,
  notification, IME and checkpoint matrix;
- real SSH/OSWorld targets and concurrent multi-agent desktop use;
- full OSWorld runs and real billable provider E2E.
