"""Checkpoint-safe, long-only periodic quote-budget DCA for Bar research/Paper.

The strategy sizes each scheduled buy from the current close, then rounds down to
an explicitly configured base-quantity step. The resulting order is a base-quantity
market intent; live execution price, fees and slippage can change the final quote
spend and remain subject to the Rust risk and venue gates.
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Mapping
from decimal import Decimal, InvalidOperation
from typing import Any, ClassVar

from .base import BaseStrategy

STRATEGY_ID = "periodic-quote-dca"
STRATEGY_VERSION = "1.0.0"
_I128_MAX = (1 << 127) - 1
_U64_MAX = (1 << 64) - 1
_PARAMETER_KEYS = {
    "quote_budget",
    "quantity_step",
    "interval_bars",
    "max_contributions",
}


def _positive_decimal_parts(value: object, name: str) -> tuple[int, int]:
    if not isinstance(value, str) or re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", value) is None:
        raise ValueError(f"{name} must be a plain positive decimal string")
    try:
        amount = Decimal(value)
    except InvalidOperation as error:
        raise ValueError(f"{name} must be a plain positive decimal string") from error
    if not amount.is_finite() or amount <= 0:
        raise ValueError(f"{name} must be positive and finite")
    sign, digits, exponent = amount.as_tuple()
    if sign:
        raise ValueError(f"{name} must be positive")
    coefficient = int("".join(str(digit) for digit in digits))
    scale = max(0, -exponent)
    if exponent > 0:
        coefficient *= 10**exponent
    while scale and coefficient % 10 == 0:
        coefficient //= 10
        scale -= 1
    if scale > 18 or coefficient > _I128_MAX:
        raise ValueError(f"{name} exceeds the exact decimal contract")
    return coefficient, scale


def _format_scaled(coefficient: int, scale: int) -> str:
    if coefficient <= 0 or scale < 0 or scale > 18:
        raise ValueError("computed quantity is outside the exact decimal contract")
    digits = str(coefficient)
    if scale == 0:
        return digits
    digits = digits.rjust(scale + 1, "0")
    result = f"{digits[:-scale]}.{digits[-scale:]}".rstrip("0").rstrip(".")
    if len(str(coefficient)) > 39:
        raise ValueError("computed quantity exceeds the exact integer range")
    return result


class PeriodicQuoteDca(BaseStrategy):
    """Buy a bounded quote budget every N observed Bars for one spot instrument.

    ``max_contributions`` limits emitted buy intents, not confirmed fills. The
    strategy does not catch up missed intervals, sell, or claim a fixed quote
    spend after fees/slippage. Use an explicit spot market spec and risk limits.
    """

    STRATEGY_ID = STRATEGY_ID
    STRATEGY_VERSION = STRATEGY_VERSION
    STRATEGY_MANIFEST: ClassVar[dict[str, Any]] = {
        "schema_version": 1,
        "strategy_id": STRATEGY_ID,
        "strategy_version": STRATEGY_VERSION,
        "parameters": {
            "quote_budget": {
                "type": "string",
                "required": False,
                "default": "10",
            },
            "quantity_step": {
                "type": "string",
                "required": False,
                "default": "0.000001",
            },
            "interval_bars": {
                "type": "integer",
                "required": False,
                "minimum": 1,
                "maximum": 1000000,
                "default": 24,
            },
            "max_contributions": {
                "type": "integer",
                "required": False,
                "minimum": 1,
                "maximum": 10000,
                "default": 12,
            },
        },
        "instrument_requirements": {
            "asset_classes": ["crypto"],
            "products": ["spot"],
            "venues": [],
            "requires_explicit_spec": True,
        },
        "data_level": "bar",
        "warmup_bars": 0,
        "dependencies": [],
        "required_capabilities": ["bar", "durable_checkpoint"],
    }

    def __init__(self, spec: Mapping[str, Any]):
        if not isinstance(spec, Mapping):
            raise TypeError("DCA strategy spec must be a mapping")
        raw_parameters = spec.get("parameters", {})
        if not isinstance(raw_parameters, Mapping):
            raise TypeError("DCA strategy parameters must be a mapping")
        unknown = sorted(set(raw_parameters) - _PARAMETER_KEYS)
        if unknown:
            raise ValueError(f"unknown DCA parameter(s): {', '.join(map(str, unknown))}")

        self.quote_budget = raw_parameters.get("quote_budget", "10")
        self.quantity_step = raw_parameters.get("quantity_step", "0.000001")
        self.quote_budget_coefficient, self.quote_budget_scale = _positive_decimal_parts(
            self.quote_budget, "quote_budget"
        )
        self.quantity_step_coefficient, self.quantity_step_scale = _positive_decimal_parts(
            self.quantity_step, "quantity_step"
        )

        self.interval_bars = raw_parameters.get("interval_bars", 24)
        self.max_contributions = raw_parameters.get("max_contributions", 12)
        if (
            isinstance(self.interval_bars, bool)
            or not isinstance(self.interval_bars, int)
            or not 1 <= self.interval_bars <= 1_000_000
        ):
            raise ValueError("interval_bars must be an integer from 1 to 1000000")
        if (
            isinstance(self.max_contributions, bool)
            or not isinstance(self.max_contributions, int)
            or not 1 <= self.max_contributions <= 10_000
        ):
            raise ValueError("max_contributions must be an integer from 1 to 10000")

        self._config_sha256 = hashlib.sha256(
            json.dumps(
                {
                    "strategy_id": STRATEGY_ID,
                    "strategy_version": STRATEGY_VERSION,
                    "quote_budget": self.quote_budget,
                    "quantity_step": self.quantity_step,
                    "interval_bars": self.interval_bars,
                    "max_contributions": self.max_contributions,
                },
                sort_keys=True,
                separators=(",", ":"),
            ).encode("utf-8")
        ).hexdigest()
        self._instrument_key: str | None = None
        self._last_bar_ts: int | None = None
        self._bars_seen = 0
        self._contributions = 0

    def on_event(self, context: Mapping[str, Any], event: Mapping[str, Any]):
        if (
            context.get("is_latest_event_in_request") is False
            and isinstance(event, Mapping)
            and set(event) == {"Bar"}
        ):
            return None
        return super().on_event(context, event)

    def on_bar(self, context: Mapping[str, Any], bar: Mapping[str, Any]):
        checkpoint = self.snapshot_state()
        try:
            return self._on_bar(context, bar)
        except Exception:
            self.restore_state(checkpoint)
            raise

    def _on_bar(self, context: Mapping[str, Any], bar: Mapping[str, Any]):
        # Runtime replays the request's full Bar snapshot to seed strategy state,
        # but decisions from earlier Bars in that same batch are discarded. Do
        # not let those historical callbacks consume contribution slots.
        if context.get("is_latest_event_in_request") is False:
            return None
        timestamp = bar.get("ts")
        if (
            isinstance(timestamp, bool)
            or not isinstance(timestamp, int)
            or not 0 < timestamp <= _U64_MAX
        ):
            raise ValueError("DCA Bar.ts must be a positive u64 integer")
        instrument = bar.get("instrument")
        instrument_key = self._instrument_key_for(instrument)
        if self._instrument_key is not None and instrument_key != self._instrument_key:
            raise ValueError("periodic DCA supports exactly one instrument per strategy instance")

        intents = []
        if self._last_bar_ts is not None:
            if timestamp < self._last_bar_ts:
                raise ValueError("DCA Bars must be strictly chronological")
            if timestamp == self._last_bar_ts:
                return self.decision(context, "Bar", bar)

        if self._bars_seen >= _U64_MAX:
            raise OverflowError("DCA observed Bar count exceeds u64")
        self._instrument_key = instrument_key
        self._last_bar_ts = timestamp
        self._bars_seen += 1
        if (
            self._bars_seen % self.interval_bars == 0
            and self._contributions < self.max_contributions
        ):
            close = self.bar_decimal(bar, "close")
            price_coefficient, price_scale = _positive_decimal_parts(
                format(close, "f"), "Bar close"
            )
            quantity = self._quantity_for_price(price_coefficient, price_scale)
            intents.append(self.buy(instrument, qty_exact=quantity))
            self._contributions += 1
        return self.decision(context, "Bar", bar, intents=intents)

    @staticmethod
    def _instrument_key_for(instrument: object) -> str:
        if not isinstance(instrument, Mapping):
            raise TypeError("DCA Bar must identify an instrument mapping")
        symbol = instrument.get("symbol")
        venue = instrument.get("venue")
        if not isinstance(symbol, str) or not symbol.strip() or not isinstance(venue, str) or not venue.strip():
            raise ValueError("DCA Bar instrument needs non-empty symbol and venue")
        return f"{symbol}.{venue}"

    def _quantity_for_price(self, price_coefficient: int, price_scale: int) -> str:
        numerator = self.quote_budget_coefficient * 10 ** (price_scale + self.quantity_step_scale)
        denominator = price_coefficient * self.quantity_step_coefficient * 10**self.quote_budget_scale
        steps = numerator // denominator
        if steps <= 0:
            raise ValueError("DCA quote_budget is below one quantity_step at this Bar close")
        quantity_coefficient = steps * self.quantity_step_coefficient
        if quantity_coefficient > _I128_MAX:
            raise ValueError("computed DCA quantity exceeds the exact integer range")
        return _format_scaled(quantity_coefficient, self.quantity_step_scale)

    def snapshot_state(self) -> dict[str, Any]:
        return {
            "schema_version": 1,
            "config_sha256": self._config_sha256,
            "instrument_key": self._instrument_key,
            "last_bar_ts": self._last_bar_ts,
            "bars_seen": self._bars_seen,
            "contributions": self._contributions,
            "event_sequence": getattr(self, "_qx_event_sequence", 0),
            "intent_sequence": getattr(self, "_qx_intent_sequence", 0),
        }

    def restore_state(self, state: Mapping[str, Any]) -> None:
        keys = {
            "schema_version",
            "config_sha256",
            "instrument_key",
            "last_bar_ts",
            "bars_seen",
            "contributions",
            "event_sequence",
            "intent_sequence",
        }
        if not isinstance(state, Mapping) or set(state) != keys:
            raise ValueError("DCA checkpoint has an invalid field set")
        schema_version = state.get("schema_version")
        if (
            isinstance(schema_version, bool)
            or not isinstance(schema_version, int)
            or schema_version != 1
            or state.get("config_sha256") != self._config_sha256
        ):
            raise ValueError("DCA checkpoint version/configuration does not match this strategy")
        instrument_key = state.get("instrument_key")
        if instrument_key is not None:
            if not isinstance(instrument_key, str) or len(instrument_key) > 512:
                raise ValueError("DCA checkpoint instrument identity is invalid")
            symbol, separator, venue = instrument_key.rpartition(".")
            if not separator or not symbol.strip() or not venue.strip():
                raise ValueError("DCA checkpoint instrument identity is invalid")
        last_bar_ts = state.get("last_bar_ts")
        if last_bar_ts is not None and (
            isinstance(last_bar_ts, bool)
            or not isinstance(last_bar_ts, int)
            or not 0 < last_bar_ts <= _U64_MAX
        ):
            raise ValueError("DCA checkpoint last_bar_ts is invalid")
        counters: dict[str, int] = {}
        for name, upper_bound in (
            ("bars_seen", _U64_MAX),
            ("contributions", self.max_contributions),
            ("event_sequence", _U64_MAX),
            ("intent_sequence", _U64_MAX),
        ):
            value = state.get(name)
            if isinstance(value, bool) or not isinstance(value, int) or not 0 <= value <= upper_bound:
                raise ValueError(f"DCA checkpoint {name} is invalid")
            counters[name] = value
        if (
            (last_bar_ts is None) != (counters["bars_seen"] == 0)
            or counters["contributions"] > counters["bars_seen"] // self.interval_bars
        ):
            raise ValueError("DCA checkpoint counters are inconsistent")
        if (instrument_key is None) != (last_bar_ts is None):
            raise ValueError("DCA checkpoint identity and cursor are inconsistent")

        self._instrument_key = instrument_key
        self._last_bar_ts = last_bar_ts
        self._bars_seen = counters["bars_seen"]
        self._contributions = counters["contributions"]
        self._qx_event_sequence = counters["event_sequence"]
        self._qx_intent_sequence = counters["intent_sequence"]


STRATEGY_CLASS = PeriodicQuoteDca
