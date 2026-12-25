"""Run OSWorld with syscity as the agent.

The loop is OSWorld's own: `lib_run_single.run_single_example` resets the VM,
calls the agent's `predict`, executes what it returns, and finally runs the
task's official evaluator. The only new thing here is which agent it is driving
(`SyscityAgent` — replay — or `SyscityStepAgent` — step, see sycity_agent.py)
and the report at the end, which keeps infrastructure errors out of the success
rate's denominator.

Usage, from inside an OSWorld checkout (it must be importable — this script
only adds its root to `sys.path`, it does not vendor it):

    cd /path/to/OSWorld
    python /path/to/syscity/bench/osworld/run.py \
        --osworld-root . \
        --mode step \
        --provider-name docker --path-to-vm /path/to/Ubuntu.vmx \
        --split test_small --max-steps 60 \
        --syscity /path/to/syscity/target/release/syscity \
        --provider deepseek --model deepseek-v4-flash \
        --result-dir ./results/syscity

`--mode replay` (the default) runs the whole task before the harness steps;
`--mode step` gives the harness the step itself. The latter is the honest one
for timing-sensitive tasks and costs one extra process per task.

Exit code is 0 when the run completed, whatever the scores were. A run that
could not start at all (bad path, missing upstream) exits 1.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import logging
import os
import subprocess
import sys
import traceback

MODES = ("replay", "step")

SPLITS = {
    "test_small": "test_small.json",
    "test_all": "test_all.json",
    "test_nogdrive": "test_nogdrive.json",
    "test_infeasible": "test_infeasible.json",
}

logger = logging.getLogger("desktopenv.syscity")


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description="OSWorld × syscity")
    parser.add_argument(
        "--osworld-root",
        default=".",
        help="OSWorld checkout to import lib_run_single/desktop_env from",
    )
    parser.add_argument(
        "--test-config-base-dir", default="evaluation_examples", help="examples live here"
    )
    parser.add_argument("--split", choices=sorted(SPLITS), default="test_small")
    parser.add_argument("--meta", default=None, help="explicit meta json path (overrides --split)")
    parser.add_argument("--domain", default="all")
    parser.add_argument("--ids", default=None, help="comma-separated example ids to keep")

    # Environment
    parser.add_argument("--provider-name", default="vmware")
    parser.add_argument("--path-to-vm", default=None)
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--screen-width", type=int, default=1920)
    parser.add_argument("--screen-height", type=int, default=1080)
    parser.add_argument(
        "--sleep-after-execution",
        type=float,
        default=0.5,
        help="seconds the harness waits after each replayed action",
    )
    parser.add_argument(
        "--vm-secret-mount", action="append", default=None, help="local_path:guest_path"
    )

    # Agent
    parser.add_argument(
        "--mode",
        choices=MODES,
        default="replay",
        help="replay: syscity runs the task, the harness re-sends its actions; "
        "step: the harness owns each step (default: replay)",
    )
    parser.add_argument("--syscity", default="syscity", help="path to the syscity binary")
    parser.add_argument("--max-steps", type=int, default=60, help="syscity's tool budget")
    parser.add_argument("--timeout", type=float, default=1800.0, help="seconds per task")
    parser.add_argument("--provider", default=None, help="syscity provider name")
    parser.add_argument("--model", default=None)
    parser.add_argument("--base-url", default=None)

    # Output
    parser.add_argument("--result-dir", default="./results/syscity")
    parser.add_argument(
        "--resume", action="store_true", help="skip tasks that already have a result.txt"
    )
    parser.add_argument(
        "--baseline",
        default=None,
        help="previous syscity.json summary to compare with (writes comparison into the report)",
    )
    return parser.parse_args(argv)


def load_upstream(root):
    """Import the OSWorld modules this runner reuses.

    They are imported from the checkout, not copied: the evaluator, the step
    loop and the result-writing conventions are the benchmark's, and a local
    fork of them would make the numbers incomparable.
    """
    root = os.path.abspath(root)
    if not os.path.isfile(os.path.join(root, "lib_run_single.py")):
        raise SystemExit(
            "{0} is not an OSWorld checkout: lib_run_single.py is missing".format(root)
        )
    if root not in sys.path:
        sys.path.insert(0, root)
    try:
        import lib_run_single  # noqa: E402
        from desktop_env.desktop_env import DesktopEnv  # noqa: E402
    except ModuleNotFoundError as error:
        raise SystemExit(
            "OSWorld's own dependencies are missing ({0}); install them into the "
            "environment that runs this script: pip install -e {1}".format(error, root)
        )
    return lib_run_single, DesktopEnv


def select_examples(meta, test_config_base_dir, domain, ids):
    wanted = set(part.strip() for part in ids.split(",") if part.strip()) if ids else None
    selected = []
    for meta_domain, example_ids in meta.items():
        if domain != "all" and meta_domain != domain:
            continue
        for example_id in example_ids:
            if wanted is not None and example_id not in wanted:
                continue
            config_path = os.path.join(
                test_config_base_dir, "examples", meta_domain, example_id + ".json"
            )
            if not os.path.isfile(config_path):
                logger.warning("skipping %s/%s: %s is missing", meta_domain, example_id, config_path)
                continue
            selected.append((meta_domain, example_id, config_path))
    return selected



def _source_commit():
    """Commit under test, without ever reading credentials or provider keys."""
    injected = os.environ.get("SYSCITY_COMMIT", "").strip()
    if injected:
        return injected
    repo = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    try:
        commit = subprocess.check_output(
            ["git", "-C", repo, "rev-parse", "HEAD"],
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return None
    return commit or None


def load_baseline(path):
    """Read a previous summary; fail clearly before a VM or model is touched."""
    try:
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    except (OSError, ValueError) as error:
        raise SystemExit("cannot read baseline {0}: {1}".format(path, error))
    if not isinstance(data, dict) or "success_rate" not in data:
        raise SystemExit(
            "{0} is not a syscity summary: success_rate is missing".format(path)
        )
    return data


def _task_results(report):
    """Map task key to pass/fail when a report carries per-task results."""
    tasks = report.get("task_results")
    if not isinstance(tasks, list):
        return {}
    return {
        item["task"]: bool(item.get("passed"))
        for item in tasks
        if isinstance(item, dict) and isinstance(item.get("task"), str)
    }


def compare_reports(current, baseline):
    """Aggregate and per-task deltas against a previous run.

    The comparison is descriptive: a regression is a task that passed in the
    baseline and did not pass now (including one that became an infrastructure
    error). No new scoring happens here; values come only from the reports.
    """
    current_rate = current.get("success_rate")
    baseline_rate = baseline.get("success_rate")
    delta = None
    if isinstance(current_rate, (int, float)) and isinstance(baseline_rate, (int, float)):
        delta = round(current_rate - baseline_rate, 6)
    current_tasks = _task_results(current)
    baseline_tasks = _task_results(baseline)
    common = sorted(set(current_tasks) & set(baseline_tasks))
    return {
        "baseline_success_rate": baseline_rate,
        "success_rate_delta": delta,
        "baseline_scored": baseline.get("scored"),
        "scored_delta": _number_delta(current.get("scored"), baseline.get("scored")),
        "baseline_passed": baseline.get("passed"),
        "passed_delta": _number_delta(current.get("passed"), baseline.get("passed")),
        "baseline_commit": baseline.get("source_commit"),
        "baseline_started_at": baseline.get("started_at"),
        "tasks_compared": len(common),
        "regressed": [
            task for task in common if baseline_tasks[task] and not current_tasks[task]
        ],
        "fixed": [
            task for task in common if current_tasks[task] and not baseline_tasks[task]
        ],
        "baseline_only": sorted(set(baseline_tasks) - set(current_tasks)),
        "current_only": sorted(set(current_tasks) - set(baseline_tasks)),
    }


def _number_delta(current, baseline):
    if isinstance(current, (int, float)) and isinstance(baseline, (int, float)):
        return current - baseline
    return None


def build_report(
    args,
    result_paths,
    scores,
    infra_errors,
    task_count,
    started_at,
    finished_at,
    source_commit,
    task_results=None,
    baseline=None,
):
    """The benchmark report: official scores plus reproducible run metadata."""
    from sycity_agent import summarize

    report = summarize(result_paths, scores, infra_errors)
    report.update(
        {
            "split": args.split if not args.meta else args.meta,
            "domain": args.domain,
            "syscity": args.syscity,
            "mode": args.mode,
            "provider": args.provider,
            "model": args.model,
            "max_steps": args.max_steps,
            "vm_provider": args.provider_name,
            "tasks_requested": task_count,
            "started_at": started_at.isoformat().replace("+00:00", "Z"),
            "finished_at": finished_at.isoformat().replace("+00:00", "Z"),
            "duration_seconds": round(
                max(0.0, (finished_at - started_at).total_seconds()), 3
            ),
            "source_commit": source_commit,
        }
    )
    if task_results is not None:
        report["task_results"] = task_results
    if baseline is not None:
        report["comparison"] = compare_reports(report, baseline)
    return report


def _read_result_passed(path, scores):
    """Read the official result file; fall back to the last reported score."""
    try:
        with open(path, "r", encoding="utf-8") as handle:
            value = handle.read().strip().splitlines()[0].strip()
        return float(value) > 0
    except (OSError, ValueError, IndexError):
        return bool(scores and scores[-1] and scores[-1] > 0)


def main(argv=None):
    args = parse_args(argv)
    logging.basicConfig(
        level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s"
    )

    baseline = load_baseline(args.baseline) if args.baseline else None
    lib_run_single, DesktopEnv = load_upstream(args.osworld_root)

    # Imported after sys.path is set, and from this file's own directory.
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    from sycity_agent import (
        SyscityAgent,
        SyscityRunFailed,
        SyscityStepAgent,
        SyscityUnavailable,
        summarize,
    )

    meta_path = args.meta or os.path.join(
        args.test_config_base_dir, SPLITS[args.split]
    )
    with open(meta_path, "r", encoding="utf-8") as handle:
        meta = json.load(handle)
    examples = select_examples(meta, args.test_config_base_dir, args.domain, args.ids)
    if not examples:
        raise SystemExit("no examples selected from {0}".format(meta_path))
    logger.info("%d example(s) from %s", len(examples), meta_path)

    os.makedirs(args.result_dir, exist_ok=True)
    started_at = datetime.now(timezone.utc)

    agent_class = SyscityStepAgent if args.mode == "step" else SyscityAgent
    agent = agent_class(
        binary=args.syscity,
        max_steps=args.max_steps,
        provider=args.provider,
        model=args.model,
        base_url=args.base_url,
        timeout=args.timeout,
    )

    env = DesktopEnv(
        provider_name=args.provider_name,
        path_to_vm=args.path_to_vm,
        action_space="pyautogui",
        screen_size=(args.screen_width, args.screen_height),
        headless=args.headless,
        os_type="Ubuntu",
        # syscity reads the accessibility tree itself, over the VM's HTTP
        # service; shipping one through the harness would only cost time.
        require_a11y_tree=False,
        vm_secret_mounts=args.vm_secret_mount,
    )
    # The service port is part of the VM address the provider hands back.
    agent.port = getattr(env, "server_port", 5000)

    if args.mode == "step":
        # One action per harness iteration, and syscity's own budget is spent
        # by actions, so the loop needs only a little slack over it.
        harness_steps = args.max_steps + 10
    else:
        # One model round can carry several tool calls, so replay needs more
        # loop iterations than syscity needs model rounds.
        harness_steps = max(50, args.max_steps * 3)

    scores = []
    result_paths = []
    infra_errors = []
    task_results = []
    try:
        for domain, example_id, config_path in examples:
            example_result_dir = os.path.join(args.result_dir, domain, example_id)
            result_file = os.path.join(example_result_dir, "result.txt")
            if args.resume and os.path.isfile(result_file):
                logger.info("skipping %s/%s (already scored)", domain, example_id)
                continue

            with open(config_path, "r", encoding="utf-8") as handle:
                example = json.load(handle)
            os.makedirs(example_result_dir, exist_ok=True)

            agent.task_id = example["id"]
            agent.artifacts_dir = example_result_dir
            logger.info("[%s/%s] %s", domain, example_id, example["instruction"])

            try:
                lib_run_single.run_single_example(
                    agent,
                    env,
                    example,
                    harness_steps,
                    example["instruction"],
                    args,
                    example_result_dir,
                    scores,
                )
                result_paths.append(result_file)
                passed = _read_result_passed(result_file, scores)
                task_results.append(
                    {
                        "task": "{0}/{1}".format(domain, example_id),
                        "passed": passed,
                    }
                )
            except SyscityUnavailable:
                raise
            except SyscityRunFailed as error:
                # syscity never got a turn: not a model failure. It is still
                # a task that did not pass in this run, so comparison with a
                # baseline counts it as a regression instead of dropping it.
                infra_errors.append("{0}/{1}: {2}".format(domain, example_id, error))
                task_results.append(
                    {
                        "task": "{0}/{1}".format(domain, example_id),
                        "passed": False,
                        "infra_error": True,
                    }
                )
                logger.error("infra error on %s/%s: %s", domain, example_id, error)
                lib_run_single.record_example_error(
                    example, domain, example_id, error, env, example_result_dir, args
                )
            except Exception as error:  # noqa: BLE001 - the harness's own per-task boundary
                infra_errors.append(
                    "{0}/{1}: {2}: {3}".format(domain, example_id, type(error).__name__, error)
                )
                task_results.append(
                    {
                        "task": "{0}/{1}".format(domain, example_id),
                        "passed": False,
                        "infra_error": True,
                    }
                )
                logger.error(
                    "exception on %s/%s:\n%s", domain, example_id, traceback.format_exc()
                )
                lib_run_single.record_example_error(
                    example, domain, example_id, error, env, example_result_dir, args
                )
    finally:
        # The step agent holds a child process; release it before the VM the
        # child is talking to goes away.
        close = getattr(agent, "close", None)
        if close is not None:
            try:
                close()
            except Exception:  # noqa: BLE001 - a failed close must not hide the scores
                logger.warning("closing the agent failed:\n%s", traceback.format_exc())
        try:
            env.close()
        except Exception:  # noqa: BLE001 - a failed close must not hide the scores
            logger.warning("closing the environment failed:\n%s", traceback.format_exc())

    report = build_report(
        args,
        result_paths,
        scores,
        infra_errors,
        len(examples),
        started_at,
        datetime.now(timezone.utc),
        _source_commit(),
        task_results=task_results,
        baseline=baseline,
    )

    summary_dir = os.path.join(args.result_dir, "summary")
    os.makedirs(summary_dir, exist_ok=True)
    summary_path = os.path.join(summary_dir, "syscity.json")
    with open(summary_path, "w", encoding="utf-8") as handle:
        json.dump(report, handle, indent=2)
        handle.write("\n")

    print(json.dumps(report, indent=2))
    print("summary written to {0}".format(summary_path))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
