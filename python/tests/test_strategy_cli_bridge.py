"""Python wheel users can access the version-matched Rust strategy command family."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from qianxing import cli
from qianxing.report_renderer import ReportRendererError


class StrategyCliBridgeTests(unittest.TestCase):
    def test_parser_preserves_strategy_arguments_for_the_bundled_cli(self):
        args = cli._parser().parse_args(["strategy", "init", "ema_cross", "--json"])

        self.assertEqual(args.strategy_argv, ["init", "ema_cross", "--json"])

    def test_strategy_command_uses_the_compatible_bundled_cli_and_passthrough_io(self):
        output = io.StringIO()
        completed = subprocess.CompletedProcess(
            ["/wheel/qianxing/_bin/qx-cli", "strategy", "list", "--json"],
            0,
        )
        with (
            patch(
                "qianxing.report_renderer._bundled_renderer",
                return_value=Path("qianxing/_bin/qx-cli"),
            ),
            patch(
                "qianxing.report_renderer.require_report_renderer",
                return_value={
                    "path": "/wheel/qianxing/_bin/qx-cli",
                    "status": "ready",
                    "version_compatibility": "matched",
                },
            ) as resolver,
            patch("qianxing.cli.subprocess.run", return_value=completed) as run,
            contextlib.redirect_stdout(output),
        ):
            status = cli.main(["strategy", "list", "--json"])

        self.assertEqual(status, 0)
        resolver.assert_called_once_with(Path("qianxing/_bin/qx-cli"))
        run.assert_called_once_with(
            ["/wheel/qianxing/_bin/qx-cli", "strategy", "list", "--json"],
            check=False,
        )
        self.assertEqual(output.getvalue(), "")

    def test_strategy_command_returns_native_cli_exit_code(self):
        completed = subprocess.CompletedProcess(["qx-cli"], 2)
        with (
            patch(
                "qianxing.report_renderer._bundled_renderer",
                return_value=Path("qianxing/_bin/qx-cli"),
            ),
            patch(
                "qianxing.report_renderer.require_report_renderer",
                return_value={"path": "qx-cli", "status": "ready", "version_compatibility": "matched"},
            ),
            patch("qianxing.cli.subprocess.run", return_value=completed),
        ):
            self.assertEqual(cli.main(["strategy", "init", "unknown"]), 2)

    def test_strategy_command_fails_closed_when_bundled_cli_is_incompatible(self):
        diagnostic = {
            "status": "mismatch",
            "path": "/wheel/qianxing/_bin/qx-cli",
            "action": "Reinstall the matching qianxing wheel.",
        }
        stderr = io.StringIO()
        with (
            patch(
                "qianxing.report_renderer._bundled_renderer",
                return_value=Path("qianxing/_bin/qx-cli"),
            ),
            patch(
                "qianxing.report_renderer.require_report_renderer",
                side_effect=ReportRendererError(diagnostic),
            ),
            patch("qianxing.cli.subprocess.run") as run,
            contextlib.redirect_stderr(stderr),
        ):
            status = cli.main(["strategy", "list"])

        self.assertEqual(status, 2)
        run.assert_not_called()
        error = json.loads(stderr.getvalue())
        self.assertEqual(error["category"], "CLI_UNAVAILABLE")
        self.assertEqual(error["renderer"]["status"], "mismatch")

    def test_strategy_command_reports_process_start_failure_as_actionable_json(self):
        stderr = io.StringIO()
        with (
            patch(
                "qianxing.report_renderer._bundled_renderer",
                return_value=Path("qianxing/_bin/qx-cli"),
            ),
            patch(
                "qianxing.report_renderer.require_report_renderer",
                return_value={
                    "path": "/wheel/qianxing/_bin/qx-cli",
                    "status": "ready",
                    "version_compatibility": "matched",
                },
            ),
            patch("qianxing.cli.subprocess.run", side_effect=FileNotFoundError("missing executable")),
            contextlib.redirect_stderr(stderr),
        ):
            status = cli.main(["strategy", "backtest", "runtime.json", "bars.json"])

        self.assertEqual(status, 2)
        error = json.loads(stderr.getvalue())
        self.assertEqual(error["category"], "CLI_UNAVAILABLE")
        self.assertIn("missing executable", error["message"])

    def test_strategy_command_rejects_a_compatible_but_nonmatching_bundled_version(self):
        stderr = io.StringIO()
        with (
            patch(
                "qianxing.report_renderer._bundled_renderer",
                return_value=Path("qianxing/_bin/qx-cli"),
            ),
            patch(
                "qianxing.report_renderer.require_report_renderer",
                return_value={
                    "path": "/wheel/qianxing/_bin/qx-cli",
                    "status": "ready",
                    "version_compatibility": "compatible",
                },
            ),
            patch("qianxing.cli.subprocess.run") as run,
            contextlib.redirect_stderr(stderr),
        ):
            status = cli.main(["strategy", "list"])

        self.assertEqual(status, 2)
        run.assert_not_called()
        error = json.loads(stderr.getvalue())
        self.assertEqual(error["category"], "CLI_UNAVAILABLE")
        self.assertIn("exactly match", error["message"])


if __name__ == "__main__":
    unittest.main()