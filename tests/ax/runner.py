"""Offline AX planning and explicitly invoked Gaal/Codex evaluations."""

import sys

if sys.version_info < (3, 11):
    sys.exit("Gaal AX tests require Python 3.11+ (tomllib). Set AX_PYTHON to a compatible interpreter.")

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import time
import tomllib

AX = Path(__file__).resolve().parent
ROOT = AX.parent.parent
L1, L2, L3 = (AX / name for name in ("layer1-errors", "layer2-tasks", "layer3-analysis"))
SKILL = ROOT / "skill/SKILL.md"
ERRORS, JUDGMENTS, RESULTS = L1 / "errors.json", L1 / "judgments.json", L2 / "results.json"


def positive(value):
    n = int(value)
    if n < 1:
        raise argparse.ArgumentTypeError("expected at least 1 agent")
    return n


def options(action):
    parser = argparse.ArgumentParser(prog=f"AX {action}", allow_abbrev=False)
    parser.add_argument("--dry-run", action="store_true", help="preview without Gaal, mux or output writes")
    if action == "run":
        parser.add_argument("--layer", type=int, choices=(1, 2, 3), action="append")
        parser.add_argument("--skip-judge", action="store_true", help="skip the Layer 1 model judge")
        parser.add_argument("--skip-dispatch", action="store_true", help="run local error cases only")
    if action == "generate":
        parser.add_argument("--pretty", action="store_true")
        parser.add_argument("--manifest", type=Path, default=L1 / "error-manifest.toml")
    if action == "judge":
        parser.add_argument("--input", type=Path, default=ERRORS)
        parser.add_argument("--output", type=Path, default=JUDGMENTS)
    if action in ("run", "tasks"):
        parser.add_argument("--task", help="run just this Layer 2 scenario")
        parser.add_argument("--agents", type=positive, help="workers per Layer 2 scenario")
    if action == "tasks":
        parser.add_argument("--output", type=Path, default=RESULTS)
    if action == "analyze":
        parser.add_argument("--results", type=Path, default=RESULTS)
        parser.add_argument("--judgments", type=Path)
    return parser.parse_args(sys.argv[2:])


def timestamp():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def publish(path, value):
    """Replace a previous report only after validating this run's response."""
    text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, indent=2)
    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(text.rstrip() + "\n")
            tmp.close()
            os.replace(tmp.name, path)
        finally:
            Path(tmp.name).unlink(missing_ok=True)
    print(f"Wrote {path}", file=sys.stderr)


def generate(args, manifest):
    cases = tomllib.loads(manifest.read_text())["errors"]
    if not cases:
        raise ValueError("empty error manifest")
    if args.dry_run:
        print(f"DRY RUN: would collect {len(cases)} local Gaal error cases")
        return
    errors = []
    for case in cases:
        argv = shlex.split(case["command"])
        if not argv or argv[0] != "gaal":
            raise ValueError(f"expected a gaal command in {case['name']}")
        if "create-handoff" in argv and "--dry-run" not in argv:
            raise ValueError("handoff error cases must use --dry-run")
        proc = subprocess.run(argv, capture_output=True, text=True)
        errors.append(dict(case, actual_exit=proc.returncode, stdout=proc.stdout, stderr=proc.stderr,
                           exit_match=proc.returncode == case["expected_exit"]))
        if not errors[-1]["exit_match"]:
            print(f"Exit mismatch for {case['name']}: expected {case['expected_exit']}, got {proc.returncode}",
                  file=sys.stderr)
    passed = sum(case["exit_match"] for case in errors)
    print(f"Exit checks: {passed}/{len(errors)} matched", file=sys.stderr)
    return {"meta": {"timestamp": timestamp(), "manifest": str(manifest), "total": len(errors),
                     "pass": passed, "fail": len(errors) - passed}, "errors": errors}


def dispatch(args, label, prompt, inputs, system=None):
    model = os.getenv("AX_MODEL", "gpt-6-luna")
    effort = os.getenv("AX_EFFORT", "high")
    if system is None:
        model = os.getenv("AX_JUDGE_MODEL", model)
        effort = os.getenv("AX_JUDGE_EFFORT", "xhigh")
    flags = ["agent-mux", "--engine", "codex", "--model", model, "--effort", effort,
             "--sandbox", "read-only", "--codex-leaf", "--skip-skills", "--cwd", str(ROOT)]
    if args.dry_run:
        sources = ", ".join(path.name for path in inputs)
        print(f"DRY RUN {label}: {shlex.join(flags)} --context-file <bundle of {sources}>")
        return

    # Mux supports one context file. Keep it available for the entire synchronous call.
    with tempfile.TemporaryDirectory(prefix="gaal-ax-") as folder:
        context = Path(folder) / "context.md"
        context.write_text("\n\n".join(f"## {path.name}\n{path.read_text()}" for path in inputs))
        flags.extend(["--context-file", str(context)])
        if system:
            flags.extend(["--system-prompt", system])
        print(f"Dispatching {label} ({model}, {effort})", file=sys.stderr)
        proc = subprocess.run([*flags, "--", prompt], capture_output=True, text=True,
                              stdin=subprocess.DEVNULL)
    try:
        result = json.loads(proc.stdout)
    except ValueError:
        raise ValueError(f"{label}: mux returned invalid JSON (exit {proc.returncode})") from None
    if not isinstance(result, dict):
        raise ValueError(f"{label}: expected a mux result object")
    error = result.get("error") or {}
    status, did = result.get("status"), result.get("dispatch_id")
    if (proc.returncode or result.get("schema_version") != 1 or status != "completed" or error
            or result.get("partial") or result.get("response_truncated")
            or not isinstance(did, str) or not did.strip()
            or not isinstance(result.get("response"), str) or not result["response"].strip()):
        problem = error.get("code") if isinstance(error, dict) else "invalid_error"
        hint = error.get("hint") if isinstance(error, dict) else None
        raise ValueError(f"{label}: mux exit={proc.returncode} status={status} id={did} "
                         f"error={problem or 'incomplete_result'} {hint or ''}")
    return result


def judge(args, source, output):
    if not args.dry_run:
        cases = json.loads(source.read_text())["errors"]
        if not isinstance(cases, list) or not cases:
            raise ValueError("Layer 1 needs a nonempty errors array")
    result = dispatch(args, "error judge", (L1 / "judge-prompt.md").read_text(), [source, SKILL])
    if args.dry_run:
        return
    ratings = json.loads(result["response"])
    if (not isinstance(ratings, list)
            or any(not isinstance(row, dict) or row.get("rating") not in ("TEACHES", "HINTS", "CRYPTIC")
                   for row in ratings)
            or sorted(row["name"] for row in ratings) != sorted(row["name"] for row in cases)):
        raise ValueError("judge must supply one named rating per error")
    publish(output, ratings)


def session_info(session_id):
    # A synchronous dispatch may finish before Gaal indexes the worker.
    if not session_id:
        return {}, "missing_id"
    proc = subprocess.run(["gaal", "inspect", session_id, "--tokens"], capture_output=True, text=True)
    if proc.returncode:
        return {}, f"exit_{proc.returncode}"
    try:
        return json.loads(proc.stdout), "indexed"
    except ValueError:
        return {}, "invalid_json"


def gaal_commands(commands):
    """Use observed commands, never guesses from the worker's prose."""
    for raw in commands:
        try:
            argv = shlex.split(raw)
            if (len(argv) == 3 and Path(argv[0]).name in ("sh", "bash", "zsh")
                    and argv[1] in ("-c", "-lc", "-cl")):
                argv = shlex.split(argv[2])
        except ValueError:
            continue
        if argv and Path(argv[0]).name == "gaal":
            yield shlex.join(["gaal", *argv[1:]])


def task_result(task, label, result, duration):
    metadata, activity = result.get("metadata") or {}, result.get("activity") or {}
    if not isinstance(metadata, dict) or not isinstance(activity, dict):
        raise ValueError(f"{label}: invalid mux metadata or activity")
    session_id = metadata.get("session_id") or result.get("session_id")
    commands = activity.get("commands_run") or []
    if session_id is not None and not isinstance(session_id, str):
        raise ValueError(f"{label}: invalid mux session ID")
    if not isinstance(commands, list) or not all(isinstance(cmd, str) for cmd in commands):
        raise ValueError(f"{label}: invalid mux command evidence")
    session, lookup = session_info(session_id)
    pattern = task["expected_command_pattern"]
    observed = list(gaal_commands(commands))
    return {"agent_label": label, "task_name": task["name"], "dispatch_id": result["dispatch_id"],
            "dispatch_exit": 0, "dispatch_duration_secs": duration, "response": result["response"],
            "expected_pattern": pattern, "session_id": session_id, "session_data": session,
            "session_lookup": lookup, "metadata": metadata, "commands_run": observed,
            "first_command_matches": bool(re.search(pattern, observed[0])) if observed else None}


def tasks(args, output):
    system = (L2 / "tasks-prompt.md").read_text()
    scenarios = tomllib.loads((L2 / "tasks.toml").read_text())["tasks"]
    selected = [t for t in scenarios if not args.task or t["name"] == args.task]
    if not selected:
        raise ValueError(f"no matching AX task: {args.task}")
    rows, count = [], 0
    for task in selected:
        agents = args.agents or positive(task.get("agents_per_task", 3))
        re.compile(task["expected_command_pattern"])
        attempts = []
        for i in range(1, agents + 1):
            label = f"{task['name']}-agent{i}"
            start = time.monotonic()
            result = dispatch(args, label, task["prompt"], [SKILL, ROOT / "docs/README.md"], system)
            count += 1
            if not args.dry_run:
                attempts.append(task_result(task, label, result, int(time.monotonic() - start)))
        rows.append({"task_name": task["name"], "category": task["category"], "prompt": task["prompt"],
                     "expected_pattern": task["expected_command_pattern"], "agents_dispatched": agents,
                     "agent_results": attempts})
    print(f"Layer 2: {count} workers across {len(rows)} tasks", file=sys.stderr)
    if not args.dry_run:
        publish(output, {"meta": {"timestamp": timestamp(), "tasks_run": len(rows),
                                 "total_dispatches": count}, "tasks": rows})


def analyze(args, results, judgments):
    inputs = [results, SKILL]
    if not args.dry_run and not json.loads(results.read_text())["tasks"]:
        raise ValueError("Layer 3 needs nonempty task results")
    if judgments:
        inputs.append(judgments)
    result = dispatch(args, "trace analysis", (L3 / "analyze-prompt.md").read_text(), inputs)
    if args.dry_run:
        return
    response = json.loads(result["response"])
    analysis, report = response["analysis"], response["report"]
    sections = {"convergence", "variance", "error_recovery", "implicit_api",
                "cost_efficiency", "recommendations"}
    if not isinstance(analysis, dict) or not sections.issubset(analysis):
        raise ValueError("analysis is missing required sections")
    if not isinstance(report, str) or not report.strip():
        raise ValueError("empty Markdown analysis report")
    publish(L3 / "analysis.json", analysis)
    publish(L3 / "analysis.md", report)


def main(action):
    args = options(action)
    if not args.dry_run and not os.getenv("GAAL_HOME"):
        os.environ["GAAL_HOME"] = str(Path.home() / ".gaal")
    if action == "generate":
        data = generate(args, args.manifest)
        if not args.dry_run:
            print(json.dumps(data, ensure_ascii=False, indent=2 if args.pretty else None))
        return
    if action == "judge":
        return judge(args, args.input, args.output)
    if action == "tasks":
        return tasks(args, args.output)
    judgments = JUDGMENTS if JUDGMENTS.is_file() else None
    if action == "analyze":
        return analyze(args, args.results, args.judgments or judgments)
    if action != "run":
        raise ValueError("unknown AX operation")
    layers = args.layer or (1, 2, 3)
    if 1 in layers:
        errors = generate(args, L1 / "error-manifest.toml")
        if not args.dry_run:
            publish(ERRORS, errors)
        judgments = None
        if not (args.skip_judge or args.skip_dispatch):
            judge(args, ERRORS, JUDGMENTS)
            judgments = JUDGMENTS
    if args.skip_dispatch:
        return
    if 2 in layers:
        tasks(args, RESULTS)
    if 3 in layers:
        analyze(args, RESULTS, judgments)


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except (ValueError, TypeError, KeyError, OSError, re.error, argparse.ArgumentTypeError) as exc:
        sys.exit(f"AX stopped: {exc}")
