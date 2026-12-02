"""Python wheel built-in quickstart keeps the Rust run and its evidence connected."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from qianxing import cli


class BuiltinQuickstartTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_builtin_quickstart_runs_selected_strategy_and_verifies_report_evidence(self):
        project = self.root / "builtin strategy"
        runtime = project / "qianxing.runtime.json"
        summary = project / "data" / "run.summary.json"
        report = project / "data" / "run.html"
        evidence = project / "data" / "run.evidence.json"
        machine_result = {
            "schema_version": 1,
            "operation": "quickstart-result",
            "status": "succeeded",
            "profile": "builtin",
            "project_root": str(project),
            "runtime_config_path": str(runtime),
            "summary_path": str(summary),
            "report_html_path": str(report),
            "evidence_bundle_path": str(evidence),
            "verification": {
                "integrity_verified": True,
                "input_identity_recomputed": True,
                "result_recomputed": False,
            },
            "run": {"run_id": "run-builtin-1", "result_hash": "result-builtin-1"},
        }
        process = types.SimpleNamespace(
            returncode=0,
            stdout="[QuickstartResult] " + json.dumps(machine_result) + "\n",
            stderr="",
        )

        def run(command, **kwargs):
            for path in (runtime, summary, report, evidence):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("verified", encoding="utf-8")
            return process

        output = io.StringIO()
        renderer = {"path": "qx-cli", "origin": "bundled", "status": "ready"}
        with (
            patch("qianxing.report_renderer.require_report_renderer", return_value=renderer),
            patch("qianxing.cli.subprocess.run", side_effect=run) as invoke,
            contextlib.redirect_stdout(output),
        ):
            status = cli.main([
                "quickstart", str(project), "--profile", "builtin", "--strategy", "rsi", "--force"
            ])

        self.assertEqual(status, 0)
        command = invoke.call_args.args[0]
        self.assertEqual(command[:2], ["qx-cli", "quickstart"])
        self.assertEqual(command[command.index("--strategy") + 1], "rsi")
        self.assertIn("--html", command)
        self.assertIn("--json-result", command)
        self.assertEqual(command[-1], "--force")
        self.assertEqual(invoke.call_args.kwargs["env"]["QX_PYTHON"], sys.executable)
        document = json.loads(output.getvalue())
        self.assertEqual(document["profile"], "builtin")
        self.assertEqual(document["strategy"], "rsi")
        self.assertEqual(document["data"]["source"], "bundled_sample")
        self.assertTrue(document["data"]["is_sample"])
        self.assertFalse(document["data"]["network_accessed"])
        self.assertFalse(document["data"]["credentials_loaded"])
        self.assertFalse(document["data"]["orders_submitted"])
        self.assertEqual(Path(document["runtime_config_path"]).resolve(), runtime.resolve())
        self.assertEqual(Path(document["report_html_path"]).resolve(), report.resolve())
        self.assertEqual(Path(document["run_evidence"]["bundle_path"]).resolve(), evidence.resolve())
        self.assertTrue(document["run_evidence"]["integrity_verified"])
        self.assertTrue(document["run_evidence"]["input_identity_recomputed"])
        self.assertEqual(document["run_evidence"]["run_id"], "run-builtin-1")

    def test_builtin_quickstart_uses_macd_default_and_rejects_non_html_before_execution(self):
        project = self.root / "default strategy"
        runtime = project / "qianxing.runtime.json"
        summary = project / "data" / "run.summary.json"
        report = project / "data" / "run.html"
        evidence = project / "data" / "run.evidence.json"
        machine_result = {
            "schema_version": 1,
            "operation": "quickstart-result",
            "status": "succeeded",
            "profile": "builtin",
            "project_root": str(project),
            "runtime_config_path": str(runtime),
            "summary_path": str(summary),
            "report_html_path": str(report),
            "evidence_bundle_path": str(evidence),
            "verification": {"integrity_verified": True, "input_identity_recomputed": True},
            "run": {"run_id": "run-builtin-2", "result_hash": "result-builtin-2"},
        }
        process = types.SimpleNamespace(
            returncode=0,
            stdout="[QuickstartResult] " + json.dumps(machine_result) + "\n",
            stderr="",
        )

        def run(command, **kwargs):
            for path in (runtime, summary, report, evidence):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("verified", encoding="utf-8")
            return process

        with (
            patch("qianxing.report_renderer.require_report_renderer", return_value={"path": "qx-cli"}),
            patch("qianxing.cli.subprocess.run", side_effect=run) as invoke,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(cli.main(["quickstart", str(project), "--profile", "builtin"]), 0)
        command = invoke.call_args.args[0]
        self.assertEqual(command[command.index("--strategy") + 1], "macd")

        invalid_project = self.root / "invalid-format"
        with (
            patch("qianxing.report_renderer.require_report_renderer") as renderer,
            patch("qianxing.cli.subprocess.run") as run_process,
            contextlib.redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(
                cli.main([
                    "quickstart", str(invalid_project), "--profile", "builtin", "--format", "html,json"
                ]),
                2,
            )
        renderer.assert_not_called()
        run_process.assert_not_called()
        self.assertFalse(invalid_project.exists())

    def test_builtin_quickstart_does_not_claim_success_without_verified_files(self):
        project = self.root / "missing-evidence"
        process = types.SimpleNamespace(
            returncode=0,
            stdout="[QuickstartResult] " + json.dumps({
                "schema_version": 1,
                "operation": "quickstart-result",
                "status": "succeeded",
                "profile": "builtin",
                "project_root": str(project),
                "runtime_config_path": str(project / "qianxing.runtime.json"),
                "summary_path": str(project / "data" / "summary.json"),
                "report_html_path": str(project / "data" / "report.html"),
                "evidence_bundle_path": str(project / "data" / "evidence.json"),
                "verification": {"integrity_verified": True, "input_identity_recomputed": True},
                "run": {"run_id": "run-builtin-3", "result_hash": "result-builtin-3"},
            }) + "\n",
            stderr="",
        )

        def run_without_evidence(command, **kwargs):
            for path in (
                project / "qianxing.runtime.json",
                project / "data" / "summary.json",
                project / "data" / "report.html",
            ):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("verified", encoding="utf-8")
            return process

        with (
            patch("qianxing.report_renderer.require_report_renderer", return_value={"path": "qx-cli"}),
            patch("qianxing.cli.subprocess.run", side_effect=run_without_evidence),
            contextlib.redirect_stderr(io.StringIO()) as stderr,
        ):
            self.assertEqual(cli.main(["quickstart", str(project), "--profile", "builtin"]), 2)
        self.assertIn("did not produce evidence_bundle_path", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()

