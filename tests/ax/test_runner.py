"""Offline regression tests. No installed Gaal, mux, credentials or model required."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

AX = Path(__file__).resolve().parent
SESSION = "01234567-89ab-cdef-1234-567812345678"
TASK = "layer2-tasks/run-tasks.sh"
JUDGE = "layer1-errors/judge-errors.sh"
ANALYSIS = "layer3-analysis/analyze-traces.sh"
TRIAL = ("--task", "command-attribution", "--agents", "1")


def stub(tool, *argv):
    mode = os.getenv("STUB_MODE")
    with Path("calls").open("a") as log:
        log.write(Path(tool).name + "\n")
    if Path(tool).name == "gaal":
        if argv == ("who", "ran", "cargo test"):
            print('{"exit_code":11}', file=sys.stderr)
            return 11
        assert argv == ("inspect", SESSION, "--tokens")
        print('{"tokens":42}')
        return 0

    def option(flag):
        assert argv.count(flag) == 1
        return argv[argv.index(flag) + 1]

    assert option("--engine") == "codex" and option("--sandbox") == "read-only"
    assert "--codex-leaf" in argv and "--skip-skills" in argv and "--json" not in argv
    task = "--system-prompt" in argv
    model = os.getenv("AX_MODEL", "gpt-6-luna")
    assert option("--model") == (model if task else os.getenv("AX_JUDGE_MODEL", model))
    assert option("--effort") == (os.getenv("AX_EFFORT", "high") if task else os.getenv("AX_JUDGE_EFFORT", "xhigh"))
    context = Path(option("--context-file")).read_text()
    assert "synthetic skill" in context
    if task:
        assert "synthetic docs" in context and "cargo" in argv[-1]
        response = "I found cargo."
    elif "## errors.json" in context:
        assert "program-guidance" in context
        response = json.dumps([{"name": "program-guidance", "rating": "TEACHES"}])
    else:
        assert "## results.json" in context and "I found cargo." in context
        if mode == "skip_judge":
            assert "## judgments.json" not in context
        else:
            assert "TEACHES" in context
        sections = ("convergence", "variance", "error_recovery", "implicit_api", "cost_efficiency")
        response = json.dumps({"analysis": {**dict.fromkeys(sections, {}), "recommendations": []},
                               "report": "# Synthetic report"})
    command = 'gaal who ran "cargo test"' if mode == "argument" else "/bin/zsh -lc 'gaal who ran cargo'"
    result = {"schema_version": 1, "status": "completed", "dispatch_id": "test-dispatch",
              "response": response, "metadata": {"session_id": SESSION},
              "activity": {"commands_run": [command]}}
    if mode == "typed":
        result.update(status="failed", error={"code": "model_not_found", "hint": "check model"})
    elif mode == "timeout":
        result.update(status="timed_out", partial=True)
    elif mode in ("partial", "response_truncated"):
        result[mode] = True
    elif mode == "missing_id":
        result.pop("dispatch_id")
    elif mode == "no_session":
        result["metadata"] = {}
    elif mode == "bad_report":
        result["response"] = "{}"
    print("invalid" if mode == "invalid" else json.dumps(result))
    return 7 if mode == "nonzero" else 0


class Rehearsal(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        self.ax = root / "tests/ax"
        for path in AX.rglob("*"):
            if path.is_file() and (path.suffix in (".sh", ".toml") or path.name.endswith("-prompt.md")
                                   or path.name == "runner.py"):
                dest = self.ax / path.relative_to(AX)
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(path, dest)
        for name in ("bin", "home", "gaal", "tmp", "skill", "docs"):
            (root / name).mkdir()
        (root / "skill/SKILL.md").write_text("synthetic skill")
        (root / "docs/README.md").write_text("synthetic docs")
        (self.ax / "layer1-errors/error-manifest.toml").write_text(
            "[[errors]]\nname=\"program-guidance\"\ncommand=\"gaal who ran 'cargo test'\"\nexpected_exit=11\n")
        for tool in ("gaal", "agent-mux"):
            path = root / "bin" / tool
            path.write_text('#!/bin/bash\nexec "$AX_PYTHON" -I -B "$STUB" --stub "$0" "$@"\n')
            path.chmod(0o700)
        self.env = dict(PATH=f"{root}/bin:/usr/bin:/bin", HOME=str(root / "home"),
                        GAAL_HOME=str(root / "gaal"), TMPDIR=str(root / "tmp"),
                        AX_PYTHON=sys.executable, STUB=str(Path(__file__).resolve()))
        self.calls = self.ax / "calls"
        self.results = self.ax / "layer2-tasks/results.json"

    def invoke(self, script, *args, fail=False, **env):
        proc = subprocess.run(["/bin/bash", script, *args], cwd=self.ax, capture_output=True,
                              text=True, env={**self.env, **env})
        self.assertEqual(proc.returncode != 0, fail, proc.stderr)
        return proc

    def test_previews_never_run_tools_or_write_outputs(self):
        for script in ("run-ax.sh", "layer1-errors/generate-errors.sh", JUDGE, TASK, ANALYSIS):
            self.invoke(script, "--dry-run")
        self.assertFalse(self.calls.exists())
        self.assertEqual(list(self.ax.rglob("*.json")), [])
        self.results.write_text("preserve")
        self.invoke("run-ax.sh", "--dry-run", *TRIAL)
        self.assertEqual(self.results.read_text(), "preserve")
        self.assertFalse(self.calls.exists())

    def test_default_plan_counts_without_calling_tools(self):
        manifest = "layer1-errors/error-manifest.toml"
        shutil.copy2(AX / manifest, self.ax / manifest)
        preview = self.invoke("run-ax.sh", "--dry-run")
        self.assertIn("42 local Gaal error cases", preview.stdout)
        self.assertIn("45 workers across 15 tasks", preview.stderr)
        self.assertEqual(preview.stdout.count("--context-file"), 47)
        self.assertFalse(self.calls.exists())

    def test_three_layers_and_model_overrides(self):
        self.invoke("run-ax.sh", *TRIAL, AX_MODEL="small", AX_EFFORT="medium",
                    AX_JUDGE_MODEL="judge", AX_JUDGE_EFFORT="high")
        row = json.loads(self.results.read_text())["tasks"][0]["agent_results"][0]
        self.assertEqual(row["dispatch_id"], "test-dispatch")
        self.assertEqual(row["session_id"], SESSION)
        self.assertEqual(row["session_data"]["tokens"], 42)
        self.assertTrue(row["first_command_matches"])
        self.assertEqual((self.ax / "layer3-analysis/analysis.md").read_text(), "# Synthetic report\n")
        self.assertIn("convergence", json.loads((self.ax / "layer3-analysis/analysis.json").read_text()))
        self.invoke("run-ax.sh", *TRIAL, "--skip-judge", STUB_MODE="skip_judge")
        json_file, md_file = self.ax / "layer3-analysis/analysis.json", self.ax / "layer3-analysis/analysis.md"
        before = (json_file.read_bytes(), md_file.read_bytes())
        self.invoke(ANALYSIS, fail=True, STUB_MODE="bad_report")
        self.assertEqual(before, (json_file.read_bytes(), md_file.read_bytes()))

    def test_failure_never_promotes_an_artifact_or_continues_fanout(self):
        self.results.write_text("preserve")
        for mode in ("typed", "timeout", "partial", "response_truncated", "invalid", "missing_id", "nonzero"):
            self.calls.unlink(missing_ok=True)
            proc = self.invoke(TASK, "--task", "command-attribution", fail=True, STUB_MODE=mode)
            if mode == "typed":
                self.assertIn("model_not_found", proc.stderr)
            self.assertEqual(self.results.read_text(), "preserve")
            self.assertEqual(self.calls.read_text().splitlines(), ["agent-mux"])

    def test_missing_session_and_argument_only_evidence(self):
        for mode in ("no_session", "argument"):
            self.invoke(TASK, *TRIAL, STUB_MODE=mode)
            row = json.loads(self.results.read_text())["tasks"][0]["agent_results"][0]
            if mode == "no_session":
                self.assertEqual(row["session_lookup"], "missing_id")
                self.assertEqual(self.calls.read_text().splitlines(), ["agent-mux"])
            else:
                self.assertFalse(row["first_command_matches"])

    def test_skip_and_invalid_judgments(self):
        self.invoke("run-ax.sh", "--skip-dispatch")
        self.assertEqual(self.calls.read_text().splitlines(), ["gaal"])
        self.invoke(JUDGE, fail=True, STUB_MODE="bad_report")
        self.assertFalse((self.ax / "layer1-errors/judgments.json").exists())
        self.invoke(TASK, "--task", "unknown", fail=True)
        manifest = self.ax / "layer1-errors/error-manifest.toml"
        manifest.write_text(manifest.read_text().replace("who ran 'cargo test'", "create-handoff latest"))
        self.calls.unlink()
        self.invoke("run-ax.sh", "--skip-dispatch", fail=True)
        self.assertFalse(self.calls.exists())
        self.invoke(TASK, "--agents", "0", fail=True)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--stub"]:
        sys.exit(stub(*sys.argv[2:]))
    unittest.main()
