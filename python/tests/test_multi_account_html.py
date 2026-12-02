from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from qianxing.reports import (
    render_multi_account_report_html,
    write_multi_account_report_html,
)


def verified_report() -> dict[str, object]:
    return {
        "schema_version": 1,
        "run_id": "batch-<script>alert(1)</script>",
        "settlement_currency": "USDT",
        "spec_fingerprint": "batch-spec-hash",
        "instrument": "multi-account[USDT]",
        "verification": {
            "verified": True,
            "run_id": "batch-run",
            "result_hash": "parent-result-hash",
            "data_fingerprint": "parent-data-hash",
            "checks": ["parent identity", "child report identities"],
            "mismatches": [],
        },
        "summary": {
            "accounts_total": 2,
            "accounts_succeeded": 1,
            "accounts_failed": 1,
            "successful_initial_cash_raw": "100000000000",
            "successful_fills": 1,
            "weighted_return_bps": 125,
            "complete": False,
        },
        "accounts": [
            {
                "account_id": "okx-<script>",
                "status": "succeeded",
                "run_id": "okx-run",
                "error_json": None,
                "report": {
                    "schema_version": 1,
                    "run_id": "okx-run",
                    "instrument": "BTCUSDT.OKX",
                    "verification": {
                        "verified": True,
                        "result_hash": "child-result-hash",
                        "mismatches": [],
                    },
                    "summary": {
                        "return_bps": 125,
                        "max_drawdown_bps": 25,
                        "successful_fills": 1,
                        "result_hash": "child-result-hash",
                        "artifact_locations": {"summary": "private/path/summary.json"},
                    },
                    "equity": {
                        "total": 2,
                        "truncated": False,
                        "rows": [
                            {"ts": 1, "equity_raw": "100000000000000000000"},
                            {"ts": 2, "equity_raw": "100125000000000000000"},
                        ],
                    },
                    "fills": {
                        "total": 1,
                        "truncated": False,
                        "rows": [
                            {
                                "ts": 2,
                                "order_id": "21",
                                "strategy_id": "sma",
                                "qty_raw": "1",
                                "price_raw": "100",
                                "fee_raw": "1",
                                "internal_path": "private/fill.csv",
                            }
                        ],
                    },
                },
            },
            {
                "account_id": "bitget",
                "status": "failed",
                "run_id": None,
                "report": None,
                "error_json": '{"api_key":"must-not-appear"}',
            },
        ],
    }


class MultiAccountHtmlTest(unittest.TestCase):
    def test_render_uses_rust_reader_and_emits_safe_offline_account_view(self) -> None:
        outcome = {"batch_id": "batch-run"}
        report = verified_report()
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ) as reader:
            page = render_multi_account_report_html(outcome)

        reader.assert_called_once_with(outcome)
        self.assertIn('id="accountSelect"', page)
        self.assertIn('id="equityChart"', page)
        self.assertIn("BigInt(points[0].equity_raw)", page)
        self.assertIn("weighted_return_bps", page)
        self.assertIn("各账户独立运行、独立本金", page)
        self.assertIn("批次不完整", page)
        self.assertIn("100125000000000000000", page)
        self.assertIn(r"\u003cscript\u003e", page)
        self.assertNotIn("<script>alert(1)</script>", page)
        self.assertNotIn("must-not-appear", page)
        self.assertNotIn("private/path/summary.json", page)
        self.assertNotIn("private/fill.csv", page)

    def test_rejects_unverified_mismatched_or_unbounded_reports(self) -> None:
        report = verified_report()
        report["verification"]["verified"] = False  # type: ignore[index]
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ):
            with self.assertRaisesRegex(ValueError, "Rust-verified"):
                render_multi_account_report_html({"batch_id": "batch-run"})

        report = verified_report()
        report["verification"]["mismatches"] = ["summary"]  # type: ignore[index]
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ):
            with self.assertRaisesRegex(ValueError, "mismatches"):
                render_multi_account_report_html({"batch_id": "batch-run"})

        report = verified_report()
        report["accounts"][0]["report"]["equity"]["rows"][0]["equity_raw"] = "1.5"  # type: ignore[index]
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ):
            with self.assertRaisesRegex(ValueError, "invalid raw value"):
                render_multi_account_report_html({"batch_id": "batch-run"})

        report = verified_report()
        report["accounts"][0]["report"]["fills"]["rows"] = [{}] * 201  # type: ignore[index]
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ):
            with self.assertRaisesRegex(ValueError, "fill rows exceed"):
                render_multi_account_report_html({"batch_id": "batch-run"})

        with (
            patch(
                "qianxing.reports.multi_account_html.read_multi_account_report_v1",
                return_value=verified_report(),
            ),
            patch("qianxing.reports.multi_account_html.MAX_INLINE_REPORT_BYTES", 32),
        ):
            with self.assertRaisesRegex(ValueError, "payload bound"):
                render_multi_account_report_html({"batch_id": "batch-run"})

    def test_writer_defaults_to_report_path_and_refuses_artifact_overwrite(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            artifact = root / "batch.json"
            outcome = {"artifact_path": str(artifact), "artifact_locations": {"summary": str(root / "summary.json")}}
            with patch(
                "qianxing.reports.multi_account_html.read_multi_account_report_v1",
                return_value=verified_report(),
            ):
                written = write_multi_account_report_html(outcome)

            self.assertEqual(written, root / "batch.report.html")
            self.assertTrue(written.is_file())
            self.assertIn("牵星多账户研究报告", written.read_text(encoding="utf-8"))

            with patch(
                "qianxing.reports.multi_account_html.read_multi_account_report_v1",
                return_value=verified_report(),
            ):
                with self.assertRaisesRegex(ValueError, "overwrite a multi-account artifact"):
                    write_multi_account_report_html(outcome, artifact)

    def test_rejects_report_status_count_drift(self) -> None:
        report = verified_report()
        report["summary"]["accounts_failed"] = 0  # type: ignore[index]
        with patch(
            "qianxing.reports.multi_account_html.read_multi_account_report_v1",
            return_value=report,
        ):
            with self.assertRaisesRegex(ValueError, "status totals"):
                render_multi_account_report_html({"batch_id": "batch-run"})


if __name__ == "__main__":
    unittest.main()
