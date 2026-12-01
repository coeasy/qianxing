"""Mutation tests for the production silent-suppression architecture gate."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import sys
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location(
    "qx_architecture_gate", ROOT / "tools" / "check_architecture.py"
)
assert SPEC is not None and SPEC.loader is not None
GATE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = GATE
SPEC.loader.exec_module(GATE)


class SilentSuppressionMutationTests(unittest.TestCase):
    def run_gate(self, lines: list[str], todo_allowlist: dict[str, int] | None = None):
        observations: list[tuple[bool, str, str]] = []
        with (
            mock.patch.object(
                GATE,
                "_production_lines_keeping_comments",
                return_value={"fixture.rs": lines},
            ),
            mock.patch.object(
                GATE,
                "TODO_MARKER_ALLOWLIST",
                {} if todo_allowlist is None else todo_allowlist,
            ),
            mock.patch.object(
                GATE,
                "check",
                side_effect=lambda ok, label, detail="": observations.append(
                    (ok, label, detail)
                ),
            ),
        ):
            GATE.silent_suppression_check()
        return observations

    def test_intentional_suppression_shapes_pass_with_local_reasons(self) -> None:
        observations = self.run_gate(
            [
                "let _ = wire.symbol; // clientOrderId owns identity",
                "// This state holds the Arrow buffer until the C ABI releases it.",
                "#[allow(dead_code)]",
                'unreachable!("validated enum excludes this branch");',
            ]
        )
        self.assertEqual(5, len(observations))
        self.assertTrue(all(ok for ok, _, _ in observations))

    def test_each_silent_suppression_mutation_fails_its_gate(self) -> None:
        mutations = (
            (["let _ = wire.symbol;"], "丢弃结构体字段值"),
            (["#[allow(dead_code)]"], "allow(dead_code)"),
            (["unreachable!()"], "unreachable!` 必须带非空消息"),
            (["todo!()"], "不得留 `todo!`/`unimplemented!` 桩"),
            (["unimplemented!()"], "不得留 `todo!`/`unimplemented!` 桩"),
            (["// TODO: implement later"], "TODO/FIXME 标记与登记表逐项相等"),
            (["// FIXME: implement later"], "TODO/FIXME 标记与登记表逐项相等"),
        )
        for lines, expected_label in mutations:
            with self.subTest(mutation=lines[0]):
                failed = [
                    label
                    for ok, label, _ in self.run_gate(lines)
                    if not ok
                ]
                self.assertEqual(
                    1,
                    len(failed),
                    f"mutation must fail exactly one gate: {lines[0]}",
                )
                self.assertIn(expected_label, failed[0])

    def test_registered_todo_markers_stay_explicit_and_pass(self) -> None:
        observations = self.run_gate(
            ["// TODO: intentionally tracked follow-up"], {"fixture.rs": 1}
        )
        self.assertTrue(all(ok for ok, _, _ in observations))


if __name__ == "__main__":
    unittest.main()
