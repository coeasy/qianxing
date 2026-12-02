"""Run the standalone Python SDK quickstart using only the installed qianxing wheel."""

from __future__ import annotations

import os
import time
from pathlib import Path

from qianxing import (
    BacktestSpec,
    BuiltinStrategySpec,
    DatasetSpec,
    preflight_backtest,
    run_backtest,
    validate_dataset,
    verify_run,
)

SCALE = 1_000_000_000
BARS_PATH = Path(__file__).with_name("bars.json").resolve()


def main() -> None:
    run_id = f"python-sdk-{os.getpid()}-{time.time_ns()}"
    output_dir = Path.cwd() / "runs" / run_id

    dataset = validate_dataset(
        DatasetSpec(dataset_id="python-sdk-sample-bars", bars_path=str(BARS_PATH))
    )
    if not dataset.usable:
        raise RuntimeError(f"sample dataset is unusable: {dataset.gaps}")
    if dataset.rows != 70:
        raise RuntimeError(f"expected 70 sample bars, received {dataset.rows}")

    spec = BacktestSpec(
        run_id=run_id,
        instrument="BTCUSDT.BINANCE",
        bars_path=str(BARS_PATH),
        settlement_currency="USDT",
        initial_cash_raw=100_000 * SCALE,
        output_dir=str(output_dir),
        seed=20261010,
        strategy=BuiltinStrategySpec(
            kind="sma_cross",
            strategy_id="python-sdk-sma-example",
            fast_window=2,
            slow_window=3,
        ),
    )

    preflight = preflight_backtest(spec)
    if not preflight.ready:
        blocked = [check for check in preflight.checks if check.status == "blocked"]
        raise RuntimeError(f"backtest preflight is blocked: {blocked}")

    outcome = run_backtest(spec)
    if outcome.fills != 1:
        raise RuntimeError(f"expected 1 sample fill, received {outcome.fills}")

    verification = verify_run(outcome)
    if not verification.verified:
        raise RuntimeError(f"run verification failed: {verification.mismatches}")

    print("Illustrative teaching data only; this is not historical market data.")
    print(f"Dataset: {dataset.dataset_id}; bars: {dataset.rows}")
    print(f"Fills: {outcome.fills}; result hash: {outcome.result_hash}")
    print(f"Verified: {verification.verified}; output: {output_dir}")
    for artifact_name in ("summary", "equity", "fills"):
        print(f"{artifact_name.title()}: {outcome.artifacts[artifact_name]}")


if __name__ == "__main__":
    main()
