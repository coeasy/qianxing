"""Contracts for the checkpoint-safe periodic quote-budget DCA strategy."""

from __future__ import annotations

import csv
import json
import tempfile
import unittest
from pathlib import Path

from qianxing_bridge.app import run_backtest_with_strategy, verify_run
from qianxing_bridge.strategy import StrategyBars, StrategyInput
from qianxing_strategy import PeriodicQuoteDca
from qianxing_strategy.class_adapter import BaseStrategyProcessAdapter
from qianxing_strategy.manifest import normalize_manifest


class PeriodicQuoteDcaTests(unittest.TestCase):
    @staticmethod
    def strategy(**parameters):
        return PeriodicQuoteDca(
            {
                "parameters": {
                    "quote_budget": "25",
                    "quantity_step": "0.001",
                    "interval_bars": 2,
                    "max_contributions": 2,
                    **parameters,
                }
            }
        )

    @staticmethod
    def bar(ts: int, close: str = "100", symbol: str = "BTCUSDT"):
        _, _, fraction = close.partition(".")
        scale = len(fraction)
        return {
            "ts": ts,
            "instrument": {"symbol": symbol, "venue": "BINANCE"},
            "close_raw": int(close.replace(".", "")) * 10 ** (9 - scale),
        }

    @staticmethod
    def context(ts: int):
        return {
            "strategy_id": PeriodicQuoteDca.STRATEGY_ID,
            "strategy_version": PeriodicQuoteDca.STRATEGY_VERSION,
            "request_id": f"dca-{ts}",
        }

    def test_exact_quote_sizing_cadence_cap_and_duplicate_bar(self):
        strategy = self.strategy()
        self.assertEqual(strategy.on_bar(self.context(1), self.bar(1))["intents"], [])

        second = strategy.on_bar(self.context(2), self.bar(2, "100"))
        self.assertEqual(second["intents"][0]["qty_exact"], {"coefficient": "25", "scale": 2})
        self.assertEqual(second["intents"][0]["side"], "Buy")
        duplicate = strategy.on_bar(self.context(2), self.bar(2, "100"))
        self.assertEqual(duplicate["intents"], [])

        restored = self.strategy()
        restored.restore_state(strategy.snapshot_state())
        self.assertEqual(restored.on_bar(self.context(3), self.bar(3))["intents"], [])
        fourth = restored.on_bar(self.context(4), self.bar(4, "125"))
        self.assertEqual(fourth["intents"][0]["qty_exact"], {"coefficient": "2", "scale": 1})
        self.assertGreater(fourth["intents"][0]["intent_id"], second["intents"][0]["intent_id"])

        self.assertEqual(restored.on_bar(self.context(5), self.bar(5))["intents"], [])
        self.assertEqual(restored.on_bar(self.context(6), self.bar(6))["intents"], [])

    def test_quantity_rounding_is_down_to_arbitrary_step(self):
        strategy = self.strategy(quote_budget="10", quantity_step="0.25", interval_bars=1)
        decision = strategy.on_bar(self.context(1), self.bar(1, "3"))
        self.assertEqual(decision["intents"][0]["qty_exact"], {"coefficient": "325", "scale": 2})

    def test_checkpoint_rejects_config_changes_and_inconsistent_state(self):
        state = self.strategy().snapshot_state()
        changed = self.strategy(quote_budget="26")
        with self.assertRaisesRegex(ValueError, "configuration"):
            changed.restore_state(state)
        malformed = self.strategy()
        state["bars_seen"] = 1
        with self.assertRaisesRegex(ValueError, "inconsistent"):
            malformed.restore_state(state)

    def test_manifest_declares_spot_only_and_durable_checkpoint_requirement(self):
        manifest = normalize_manifest(
            PeriodicQuoteDca.STRATEGY_MANIFEST,
            strategy_id=PeriodicQuoteDca.STRATEGY_ID,
            strategy_version=PeriodicQuoteDca.STRATEGY_VERSION,
            dependencies=[],
        )
        self.assertEqual(manifest["instrument_requirements"]["products"], ["spot"])
        self.assertIn("durable_checkpoint", manifest["required_capabilities"])

    def test_runtime_startup_ignores_history_and_restart_restores_schedule(self):
        scale = 10**9

        def request(prices: list[int], checkpoint=None):
            timestamps = tuple(range(1, len(prices) + 1))
            bars = StrategyBars(
                source="periodic-dca-runtime-checkpoint",
                ts=timestamps,
                open_raw=tuple(price * scale for price in prices),
                high_raw=tuple(price * scale for price in prices),
                low_raw=tuple(price * scale for price in prices),
                close_raw=tuple(price * scale for price in prices),
                volume_raw=(100 * scale,) * len(prices),
            )
            return StrategyInput(
                request_id=f"periodic-dca-{len(prices)}",
                strategy_id=PeriodicQuoteDca.STRATEGY_ID,
                strategy_version=PeriodicQuoteDca.STRATEGY_VERSION,
                data_fingerprint="e" * 64,
                as_of=timestamps[-1],
                instrument="BTCUSDT.BINANCE",
                risk_state="clear",
                bars=bars,
                schema_version=4 if checkpoint is not None else 1,
                strategy_checkpoint=checkpoint,
            )

        first_adapter = BaseStrategyProcessAdapter(self.strategy())
        first_request = request([100] * 10)
        first = first_adapter(first_request)
        self.assertEqual(first["intents"], [])
        startup_state = first_adapter.strategy.snapshot_state()
        self.assertEqual(startup_state["bars_seen"], 1)
        self.assertEqual(startup_state["event_sequence"], 1)
        first_checkpoint = first_adapter.strategy_checkpoint(first_request)
        first_adapter.commit()

        second_adapter = BaseStrategyProcessAdapter(self.strategy())
        second_request = request([100] * 10 + [125], first_checkpoint)
        second = second_adapter(second_request)
        self.assertEqual(second["intents"][0]["qty_exact"], "0.2")
        second_checkpoint = second_adapter.strategy_checkpoint(second_request)
        second_adapter.commit()

        third_adapter = BaseStrategyProcessAdapter(self.strategy())
        third_request = request([100] * 10 + [125, 125], second_checkpoint)
        third = third_adapter(third_request)
        self.assertEqual(third["intents"], [])
        third_checkpoint = third_adapter.strategy_checkpoint(third_request)
        third_adapter.commit()

        fourth_adapter = BaseStrategyProcessAdapter(self.strategy())
        fourth_request = request([100] * 10 + [125, 125, 100], third_checkpoint)
        fourth = fourth_adapter(fourth_request)
        self.assertEqual(fourth["intents"][0]["qty_exact"], "0.25")
        self.assertGreater(
            fourth["intents"][0]["intent_id"],
            second["intents"][0]["intent_id"],
        )
        fourth_checkpoint = fourth_adapter.strategy_checkpoint(fourth_request)
        fourth_adapter.commit()

        replay_adapter = BaseStrategyProcessAdapter(self.strategy())
        replay_request = request([100] * 10 + [125, 125, 100], fourth_checkpoint)
        replay = replay_adapter(replay_request)
        self.assertEqual(replay["intents"], [])
        replay_adapter.commit()

    def test_invalid_inputs_fail_closed(self):
        for parameters in (
            {"quote_budget": 10},
            {"quantity_step": "0"},
            {"interval_bars": True},
            {"max_contributions": 0},
            {"unexpected": 1},
        ):
            with self.subTest(parameters=parameters), self.assertRaises(ValueError):
                self.strategy(**parameters)

        too_small = self.strategy(quote_budget="0.01", quantity_step="0.1", interval_bars=1)
        before = too_small.snapshot_state()
        with self.assertRaisesRegex(ValueError, "below one quantity_step"):
            too_small.on_bar(self.context(1), self.bar(1, "100"))
        self.assertEqual(too_small.snapshot_state(), before)

    def test_one_instrument_and_monotone_bar_sequence_are_required(self):
        strategy = self.strategy(interval_bars=1)
        strategy.on_bar(self.context(2), self.bar(2))
        with self.assertRaisesRegex(ValueError, "strictly chronological"):
            strategy.on_bar(self.context(1), self.bar(1))
        with self.assertRaisesRegex(ValueError, "exactly one instrument"):
            strategy.on_bar(self.context(3), self.bar(3, symbol="ETHUSDT"))

    def test_rust_backtest_matches_scheduled_exact_quantity_intents(self):
        scale = 10**9
        closes = [100, 100, 100, 125, 125, 50]
        with tempfile.TemporaryDirectory(prefix="qx-periodic-dca-") as temporary:
            root = Path(temporary)
            bars_path = root / "bars.json"
            bars_path.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "instrument": "BTCUSDT.BINANCE",
                        "source": "periodic-dca-contract-test",
                        "ts": list(range(1, len(closes) + 1)),
                        "open_raw": [price * scale for price in closes],
                        "high_raw": [price * scale for price in closes],
                        "low_raw": [price * scale for price in closes],
                        "close_raw": [price * scale for price in closes],
                        "volume_raw": [100 * scale] * len(closes),
                    }
                ),
                encoding="utf-8",
            )
            spec = {
                "schema_version": 1,
                "run_id": "periodic-dca-backtest-contract",
                "instrument": "BTCUSDT.BINANCE",
                "bars_path": str(bars_path),
                "settlement_currency": "USDT",
                "initial_cash_raw": 1000 * scale,
                "seed": 20261203,
                "output_dir": str(root / "run"),
                "strategy": {
                    "kind": "sma_cross",
                    "strategy_id": PeriodicQuoteDca.STRATEGY_ID,
                    "quantity_raw": scale,
                    # Rust requires canonical built-in knobs for caller-supplied callbacks.
                    "fast_window": 5,
                    "slow_window": 20,
                },
                "market_spec": {
                    "instrument": {"symbol": "BTCUSDT", "venue": "BINANCE"},
                    "product": "spot",
                    "base_currency": "BTC",
                    "quote_currency": "USDT",
                    "settlement_currency": "USDT",
                    "contract_size": scale,
                    "linear": False,
                    "inverse": False,
                    "price_tick": 1_000_000,
                    "qty_step": 1_000_000,
                    "min_qty": 1_000_000,
                    "min_notional_raw": 1_000_000_000,
                    "max_leverage": 1,
                    "maintenance_margin_bps": 0,
                    "valid_from": 0,
                    "valid_to": None,
                    "exact_rules": {
                        "contract_size": {"coefficient": "1", "scale": 0},
                        "price_tick": {"coefficient": "1", "scale": 3},
                        "quantity_step": {"coefficient": "1", "scale": 3},
                        "minimum_quantity": {"coefficient": "1", "scale": 3},
                        "minimum_notional": {"coefficient": "1", "scale": 0},
                    },
                },
                "fee_schedule": {"maker_fee_bps": 0, "taker_fee_bps": 0},
            }
            strategy = self.strategy()
            result = run_backtest_with_strategy(
                spec,
                strategy,
                strategy_id=PeriodicQuoteDca.STRATEGY_ID,
                strategy_version=PeriodicQuoteDca.STRATEGY_VERSION,
                source_sha256="d" * 64,
            )

            verification = verify_run(result)
            self.assertTrue(verification["verified"], verification["mismatches"])
            with Path(result["artifacts"]["fills"]).open(encoding="utf-8", newline="") as stream:
                fills = list(csv.DictReader(stream))
            self.assertEqual([row["qty_raw"] for row in fills], ["0", "0"])
            self.assertEqual([row["qty_exact"] for row in fills], ["0.25", "0.2"])


if __name__ == "__main__":
    unittest.main()
