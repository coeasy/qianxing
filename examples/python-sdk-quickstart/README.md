# Python SDK quickstart

This standalone consumer example uses only the published `qianxing` wheel and Python's standard library. It validates a local dataset, preflights and runs an SMA backtest, then verifies the generated run artifacts.

The bundled 70-bar file is illustrative teaching data, not historical market data. The example makes no network requests and needs no exchange account, API key, Rust toolchain, or `qx-cli` installation.

From this directory, install the stable SDK and run the example:

```bash
python -m pip install -r requirements.txt
python main.py
```

Each run writes its artifacts to a new `runs/<run-id>/` directory under the current working directory. The output includes the dataset fingerprint, fill count, deterministic result hash, verification status, and paths to the summary, equity, and fills artifacts.

The CI wheel matrix runs this same script from outside the source tree against the wheel it just built and installed.
