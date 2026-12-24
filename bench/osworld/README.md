# OSWorld benchmark for syscity

This directory joins syscity to an existing OSWorld checkout. OSWorld keeps the
VM lifecycle, task loop and official evaluator; syscity supplies the agent and
its actions. Nothing here writes a score or substitutes for the official
evaluator.

## Prerequisites

- An OSWorld checkout with its own Python dependencies installed.
- A supported OSWorld VM provider (for example Docker, VMware, VirtualBox) and
  the VM image described by that checkout.
- A built syscity binary (`cargo build --release`).
- A model provider key in the environment expected by syscity. Never write keys
  into this directory, command arguments recorded in reports, or checked-in
  files.

Run from the OSWorld checkout so the upstream modules are importable; `run.py`
only inserts the checkout root on `sys.path` and does not vendor it.

## Modes

- `--mode step` (recommended): syscity observes after each harness action and
  decides the next action against the fresh screen. This is the ordering that
  timing-sensitive tasks depend on.
- `--mode replay`: syscity runs one whole task first and records its action
  sequence; OSWorld replays those actions. Faster, but decisions after the
  first are made from syscity's own accumulated view rather than a fresh
  observation after each harness pause.

Both modes are one task at a time because a VM is reset per task and syscity
element ids belong to one observation generation.

## Smoke first

Use a small fixed subset before a full run. Task ids come from the OSWorld
checkout's own metadata files, not from this repository.

```bash
cd /path/to/OSWorld
python /path/to/syscity/bench/osworld/run.py \
  --osworld-root . \
  --mode step \
  --provider-name docker \
  --path-to-vm /path/to/Ubuntu.vmx \
  --split test_small \
  --ids TASK_ID_1,TASK_ID_2 \
  --max-steps 60 \
  --syscity /path/to/syscity/target/release/syscity \
  --provider <provider> --model <model> \
  --result-dir ./results/syscity-smoke
```

`--meta /path/to/meta.json` selects an explicit task list instead of a named
split. Keep the selected ids and run directory with the report when comparing
runs.

## Baseline and trend

Pass a previous `summary/syscity.json` with `--baseline` to compare the new run
against it. The report gains a `task_results` list and a `comparison` object:

```bash
python /path/to/syscity/bench/osworld/run.py ... \
  --baseline ./results/syscity-previous/summary/syscity.json
```

`comparison` carries the success-rate and pass-count deltas, plus `regressed`
(`baseline passed`, now not passed — an infrastructure error counts as not
passed), `fixed`, and tasks that exist only in one side. Reports written before
`task_results` existed still compare at the aggregate level.

The weekly self-hosted workflow (`.github/workflows/osworld-weekly.yml`) is
gated by the repository variable `OSWORLD_RUNNER_ENABLED=true`, so it does not
queue on repositories without an OSWorld runner. It expects a self-hosted
runner labeled `osworld`, `OSWORLD_ROOT` pointing at an OSWorld checkout, VM
provider/image settings, and the model credentials in repository variables and
secrets. Each run keeps `summary/syscity.json` as an artifact; point the next
run at the previous artifact when you want a trend delta.

## Full run

Use the same command without `--ids` and with the intended split, for example
`--split test_all` as supported by the OSWorld checkout. Full runs take hours,
launch real VMs and make billable model requests. They are intentionally not
part of PR CI or `cargo test`; run them manually or from a self-hosted runner
with the VM infrastructure and credentials already available.

## Report and infrastructure errors

The runner writes `summary/syscity.json` under `--result-dir` and prints the
same object. It includes:

- official OSWorld scores summarized as `scored`, `passed`, `success_rate`,
  `result_paths`;
- `infra_errors` and `infra_error_examples`, excluded from the success-rate
  denominator (a run with no scores reports `success_rate: null`, not zero);
- reproducible metadata: `split`, `domain`, `mode`, `provider`, `model`,
  `max_steps`, `vm_provider`, `tasks_requested`, `started_at`, `finished_at`,
  `duration_seconds`, `syscity` path, and `source_commit` (from
  `SYSCITY_COMMIT` or the checkout's `git rev-parse HEAD` when available).

An infrastructure error means syscity could not complete a turn because the
process failed to start, the provider/transport failed, or the harness raised.
It is not a task the model answered incorrectly. Fix the environment and rerun
that task rather than counting it as a failed score.

## Offline tests

The join and report tests need no OSWorld checkout, VM, model key or Rust
build:

```bash
python3 bench/osworld/test_sycity_agent.py
```

They cover ordered action replay, the step protocol's request/response
ordering, infrastructure errors staying out of the success-rate denominator,
and the report metadata/no-environment-secret boundary.
