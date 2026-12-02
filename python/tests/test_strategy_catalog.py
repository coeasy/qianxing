"""The Python strategy chooser must mirror and execute the Rust catalog."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from typing import get_args, get_type_hints

from qianxing.app import (
    BacktestSpec,
    BuiltinStrategySpec,
    ExperimentParameterRange,
    ExperimentParameterSpace,
    list_builtin_strategies,
    list_builtin_strategy_recipes,
    run_backtest,
    verify_run,
)
from qianxing_bridge import native


class ParameterTypingContractTest(unittest.TestCase):

    def test_typed_parameter_names_cover_rust_sizing_and_depth_maker_dimensions(self) -> None:
        names = set(get_args(get_type_hints(ExperimentParameterSpace)["name"]))
        self.assertEqual(
            names,
            {
                "fast_window",
                "slow_window",
                "period",
                "threshold_bps",
                "quantity_raw",
                "target_notional_raw",
                "target_available_margin_bps",
                "target_volatility_bps",
                "target_kelly_fraction_bps",
                "market_making_spread_bps",
                "market_making_quote_qty_raw",
                "market_making_max_inventory_raw",
                "market_making_tick_size_raw",
                "market_making_inventory_skew_bps",
            },
        )

    def test_continuous_parameter_names_stay_open_for_callback_parameters(self) -> None:
        # Rust built-in dimensions are checked against the schema at execution;
        # custom callback strategies may use any valid declared identifier.
        self.assertIs(get_type_hints(ExperimentParameterRange)["name"], str)


class StrategyCatalogTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if not native.available():
            raise unittest.SkipTest("build qx-python native extension to query Rust strategy catalog")

    def test_python_catalog_matches_typed_choices_and_rust_backtest_partitions(self) -> None:
        catalog = list_builtin_strategies()
        names = {item.name for item in catalog}
        typed_choices = set(get_args(get_type_hints(BuiltinStrategySpec)["kind"]))
        self.assertEqual(names, typed_choices)
        self.assertEqual(len(catalog), 17)
        self.assertEqual(
            {item.name for item in catalog if item.requires_reference_leg},
            {
                "pairs_arbitrage",
                "basis_arbitrage",
                "cross_venue_arbitrage",
                "spot_futures_arbitrage",
            },
        )
        self.assertEqual(next(item for item in catalog if item.name == "macd").signal_knobs, ())
        self.assertTrue(all(item.description.strip() for item in catalog))

    def test_recipes_match_all_builtin_strategies_and_disclose_required_costs(self) -> None:
        recipes = list_builtin_strategy_recipes()
        self.assertEqual(len(recipes), 17)
        self.assertEqual({recipe.name for recipe in recipes}, {item.name for item in list_builtin_strategies()})
        for recipe in recipes:
            self.assertTrue(recipe.id.endswith(".v1"))
            self.assertIn(
                recipe.market_scope,
                {"single_instrument_ohlcv", "aligned_two_instrument_ohlcv"},
            )
            self.assertTrue(recipe.market_suitability)
            self.assertTrue(recipe.cost_inputs)
            self.assertTrue(recipe.fee_slippage_assumptions)
            self.assertTrue(recipe.risk_notes)
            self.assertTrue(recipe.validation_notes)
            self.assertTrue(recipe.live_use_restrictions)
            for parameter in recipe.signal_parameters:
                if parameter.configurable:
                    self.assertIsNotNone(parameter.minimum_inclusive)
                    self.assertLessEqual(parameter.minimum_inclusive, parameter.default_value)
                else:
                    self.assertIsNone(parameter.minimum_inclusive)
                    self.assertIsNone(parameter.maximum_inclusive)
                    self.assertIsNone(parameter.exclusive_less_than)
        macd = next(recipe for recipe in recipes if recipe.name == "macd")
        self.assertEqual(
            [(item.name, item.default_value, item.configurable) for item in macd.signal_parameters],
            [("fast_period", 12, False), ("slow_period", 26, False), ("signal_period", 9, False)],
        )
        pairs = next(recipe for recipe in recipes if recipe.name == "pairs_arbitrage")
        self.assertEqual(pairs.required_inputs, ("primary_bar_series", "reference_bar_series"))
        self.assertTrue(any("funding" in item for item in pairs.cost_inputs))
        self.assertEqual(pairs.market_scope, "aligned_two_instrument_ohlcv")

    def test_selecting_catalog_entry_runs_and_verifies_shared_rust_backtest(self) -> None:
        selected = next(
            item for item in list_builtin_strategies() if item.name == "ema_cross"
        )
        repository_root = Path(__file__).resolve().parents[2]
        bars_path = repository_root / "deploy" / "qianxing.bar-frame.example.json"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            spec = BacktestSpec(
                run_id="catalog-selected-ema",
                instrument="BTCUSDT.BINANCE",
                bars_path=str(bars_path),
                settlement_currency="USDT",
                initial_cash_raw=100_000_000_000_000,
                output_dir=str(root / "run"),
                strategy=BuiltinStrategySpec(
                    kind=selected.name,
                    strategy_id=f"catalog-{selected.name}",
                    fast_window=2,
                    slow_window=3,
                ),
            )
            outcome = run_backtest(spec)
            self.assertEqual(outcome.run_id, spec.run_id)
            self.assertTrue(verify_run(outcome).verified)


if __name__ == "__main__":
    unittest.main()
