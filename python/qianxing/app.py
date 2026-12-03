"""Typed Python facade for the versioned qx-app use cases.

Typed facade for schemas currently implemented by qx-app. Every candidate
backtest and comparison is executed by the shared Rust application layer.
Tick, OrderBook, two-leg Bar backtests, parameter experiments, and run lifecycles use shared Rust application use cases. Paper and Live command clients submit to the Rust API and reuse its configured workers.
"""

from __future__ import annotations

import asyncio
import json
import math
import sys
import time
from collections.abc import Mapping, Sequence
from dataclasses import asdict, dataclass, field, is_dataclass, replace
from decimal import Decimal, InvalidOperation
from pathlib import Path
from typing import Any, Generic, Literal, TypedDict, TypeVar
from urllib.parse import urlencode

from qianxing_bridge import native
from .sdk_diagnostics import (
    _compare_cli_platform,
    _normalize_architecture,
    _probe_qx_cli,
    _sdk_package_version,
    doctor as _sdk_doctor,
)

# 远端客户端的路由表：Python 侧对 qx-api 路由表的**唯一**声明面。
# 门禁 `client_route_wiring_check` 逐条与 qx-api 的分派表核对——这里写了一个后端不存在的
# 路径，会在门禁当场变红，而不是等用户跑到那一步才拿到 404。`{run_id}` 是路径模板占位符，
# 调用侧用 `.format(run_id=...)` 填。
APP_ROUTE_TEMPLATES: dict[str, str] = {
    "application_capabilities": "/app/capabilities",
    "product_capability_query": "/app/capabilities/query",
    "provider_preflight": "/app/capabilities/providers/preflight",
    "builtin_strategy_catalog": "/app/strategies",
    "builtin_strategy_recipes": "/app/strategy-recipes",
    "validate_dataset": "/app/validate-dataset",
    "preflight_backtest": "/app/backtest/preflight",
    "backtest": "/app/backtest",
    "provider_backtest": "/app/provider-backtest",
    "provider_depth_backtest": "/app/provider-depth-backtest",
    "read_provider_report": "/app/read-provider-report",
    "read_provider_depth_report": "/app/read-provider-depth-report",
    "read_multi_account_joint_report": "/app/read-multi-account-joint-report",
    "read_multi_leg_report": "/app/read-multi-leg-report",
    "multi_account_backtest": "/app/multi-account-backtest",
    "multi_account_backtest_start": "/app/multi-account-backtest/start",
    "multi_account_joint_backtest": "/app/multi-account-joint-backtest",
    "multi_account_joint_backtest_start": "/app/multi-account-joint-backtest/start",
    "multi_account_depth_backtest": "/app/multi-account-depth-backtest",
    "multi_account_depth_backtest_start": "/app/multi-account-depth-backtest/start",
    "multi_market_backtest": "/app/multi-market-backtest",
    "multi_market_backtest_start": "/app/multi-market-backtest/start",
    "multi_market_depth_backtest": "/app/multi-market-depth-backtest",
    "multi_market_depth_backtest_start": "/app/multi-market-depth-backtest/start",
    "multi_market_experiment": "/app/run-multi-market-experiment",
    "multi_market_experiment_start": "/app/run-multi-market-experiment/start",
    "multi_market_depth_experiment": "/app/run-multi-market-depth-experiment",
    "multi_market_depth_experiment_start": "/app/run-multi-market-depth-experiment/start",
    "backtest_start": "/app/backtest/start",
    "verify": "/app/verify",
    "verify_depth": "/app/verify-depth",
    "research_artifacts": "/app/research-artifacts",
    "compare_runs": "/app/compare-runs",
    "plan_risk_parity": "/app/plan-risk-parity",
    "plan_algo_execution": "/app/plan-algo-execution",
    "plan_capital_allocation": "/app/plan-capital-allocation",
    "paper_algo_start": "/app/paper/algo-executions/start",
    "paper_algo_get": "/app/paper/algo-executions/get",
    "paper_algo_cancel": "/app/paper/algo-executions/cancel",
    "paper_algo_list": "/app/paper/algo-executions/list",
    "run_experiment": "/app/run-experiment",
    "run_experiment_start": "/app/run-experiment/start",
    "depth_backtest": "/app/depth-backtest",
    "depth_backtest_start": "/app/depth-backtest/start",
    "depth_experiment": "/app/run-depth-experiment",
    "depth_experiment_start": "/app/run-depth-experiment/start",
    "multi_leg_backtest": "/app/multi-leg-backtest",
    "multi_leg_backtest_start": "/app/multi-leg-backtest/start",
    "multi_leg_experiment": "/app/run-multi-leg-experiment",
    "multi_leg_experiment_start": "/app/run-multi-leg-experiment/start",
    "paper_commands": "/app/paper/commands",
    "live_commands": "/app/live/commands",
    "control_audit": "/control/audit",
    "run_status": "/app/runs/{run_id}",
    "run_events": "/app/runs/{run_id}/events",
    "run_cancel": "/app/runs/{run_id}/cancel",
    "live_events": "/events/live",
    "account_activity": "/account/activity",
}

_ACCOUNT_READ_PATHS = {
    "snapshot": "/account/snapshot",
    "activity": APP_ROUTE_TEMPLATES["account_activity"],
    "balances": "/account/balances",
    "positions": "/account/positions",
    "orders": "/account/orders",
    "ledger": "/account/ledger",
    "reconcile_reports": "/reconcile/reports",
    "portfolio": "/account/portfolio",
}


# 方案 §9：「`wait()` 默认有限时；无限等待仅由调用方显式请求并可取消」。原生句柄原来的缺省是
# `None`——调用方一个参数都不写就拿到了无限等待，而远端句柄的缺省是 30 s：同一个 SDK 的两条腿
# 对"等多久"给了两个相反的答案。这里把缺省统一成有限的 30 s，`None` 保留为**显式**的无限等待。
DEFAULT_RUN_WAIT_MS = 30_000


class QianxingError(RuntimeError):
    """Base class for stable application-layer errors."""

    def __init__(self, message: str, *, payload: dict[str, Any] | None = None):
        super().__init__(message)
        self.payload = payload or {}
        self.code = self.payload.get("category", "INTERNAL_INVARIANT")
        self.category = self.code
        self.correlation_id = self.payload.get("correlation_id")
        self.action = self.payload.get("action")
        self.retry = self.payload.get("retry")


class OutcomeUnknownError(QianxingError):
    """A remote mutation may have been applied; inspect its state before retrying."""

    def __init__(self, operation: str, recovery_id: str | None, cause: BaseException):
        self.operation = operation
        self.recovery_id = recovery_id
        self.cause = cause
        super().__init__(
            f"remote operation {operation} has an unknown outcome; inspect server state before retrying",
            payload={"category": "OUTCOME_UNKNOWN", "operation": operation,
                     "recovery_id": recovery_id, "retry": False},
        )


class AppError(QianxingError):
    """A stable qx-app failure with machine-readable category and action."""


class InvalidInputError(AppError):
    pass


class DataUnavailableError(AppError):
    pass


class FidelityInsufficientError(AppError):
    pass


class PermissionDeniedError(AppError):
    pass


class ConflictError(AppError):
    pass


class AppTimeoutError(AppError):
    pass


class StorageFailureError(AppError):
    pass


class InternalInvariantError(AppError):
    pass


_APP_ERRORS: dict[str, type[AppError]] = {
    "INVALID_INPUT": InvalidInputError,
    "DATA_UNAVAILABLE": DataUnavailableError,
    "FIDELITY_INSUFFICIENT": FidelityInsufficientError,
    "PERMISSION_DENIED": PermissionDeniedError,
    "CONFLICT": ConflictError,
    "TIMEOUT": AppTimeoutError,
    "STORAGE_FAILURE": StorageFailureError,
    "INTERNAL_INVARIANT": InternalInvariantError,
}


_ResultT = TypeVar("_ResultT")


def _translate_native_error(exc: BaseException) -> QianxingError:
    try:
        error = json.loads(str(exc))
    except (TypeError, ValueError):
        return QianxingError(str(exc))
    if not isinstance(error, dict):
        return QianxingError(str(exc))
    error_type = _APP_ERRORS.get(error.get("category"), AppError)
    return error_type(error.get("message", str(exc)), payload=error)


def _encode_payload(value: Any) -> str:
    payload = (
        value.to_dict()
        if hasattr(value, "to_dict")
        else asdict(value)
        if is_dataclass(value)
        else value
    )
    return payload if isinstance(payload, str) else json.dumps(
        payload, ensure_ascii=False, separators=(",", ":")
    )


def _invoke(call: Any, value: Any, *extra_values: Any) -> dict[str, Any]:
    try:
        return json.loads(
            call(
                _encode_payload(value),
                *(None if extra is None else _encode_payload(extra) for extra in extra_values),
            )
        )
    except Exception as exc:
        raise _translate_native_error(exc) from exc


@dataclass(frozen=True)
class DatasetSpec:
    dataset_id: str
    bars_path: str
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class BuiltinStrategyInfo:
    """Discoverable built-in strategy metadata projected from the Rust strategy crate."""

    name: str
    description: str
    signal_knobs: tuple[str, ...]
    requires_reference_leg: bool


@dataclass(frozen=True)
class StrategyRecipeParameter:
    name: str
    config_key: str | None
    default_value: int
    minimum_inclusive: int | None
    maximum_inclusive: int | None
    exclusive_less_than: str | None
    unit: str
    configurable: bool
    description: str


@dataclass(frozen=True)
class BuiltinStrategyRecipe:
    id: str
    name: str
    family: str
    description: str
    # `None` means a v1 server omitted this classification; never infer it from the strategy name.
    market_scope: str | None
    market_suitability: tuple[str, ...]
    required_inputs: tuple[str, ...]
    signal_parameters: tuple[StrategyRecipeParameter, ...]
    cost_inputs: tuple[str, ...]
    fee_slippage_assumptions: tuple[str, ...]
    risk_notes: tuple[str, ...]
    validation_notes: tuple[str, ...]
    live_use_restrictions: tuple[str, ...]
    product_timeframe_scope: tuple[str, ...] = ()
    minimum_history_bars: int | None = None
    warmup_rule: str | None = None
    target_position_rule: str | None = None
    short_conditions: tuple[str, ...] = ()
    exit_protection_intent: str | None = None
    example_data_requirements: tuple[str, ...] = ()
    runnable_entry: str | None = None


_BUILTIN_STRATEGY_INFO_KEYS = frozenset(
    {"name", "description", "signal_knobs", "requires_reference_leg"}
)


def _parse_builtin_strategy_catalog(value: Any) -> tuple[BuiltinStrategyInfo, ...]:
    if not isinstance(value, list):
        raise TypeError("strategy catalog must be a JSON array")
    if not value:
        raise ValueError("strategy catalog must not be empty")
    result: list[BuiltinStrategyInfo] = []
    names: set[str] = set()
    for index, entry in enumerate(value):
        if not isinstance(entry, dict) or set(entry) != _BUILTIN_STRATEGY_INFO_KEYS:
            raise ValueError(f"strategy catalog entry {index} has an invalid field set")
        name = entry["name"]
        description = entry["description"]
        signal_knobs = entry["signal_knobs"]
        requires_reference_leg = entry["requires_reference_leg"]
        if (
            not isinstance(name, str)
            or not name
            or not isinstance(description, str)
            or not description
            or not isinstance(signal_knobs, list)
            or any(not isinstance(knob, str) or not knob for knob in signal_knobs)
            or len(set(signal_knobs)) != len(signal_knobs)
            or type(requires_reference_leg) is not bool
            or name in names
        ):
            raise ValueError(f"strategy catalog entry {index} has invalid field values")
        names.add(name)
        result.append(
            BuiltinStrategyInfo(
                name=name,
                description=description,
                signal_knobs=tuple(signal_knobs),
                requires_reference_leg=requires_reference_leg,
            )
        )
    return tuple(result)


_STRATEGY_RECIPE_V2_KEYS = frozenset(
    {
        "id", "name", "family", "description", "market_scope", "market_suitability",
        "required_inputs", "signal_parameters", "cost_inputs", "fee_slippage_assumptions",
        "risk_notes", "validation_notes", "live_use_restrictions",
    }
)
_STRATEGY_RECIPE_KEYS = _STRATEGY_RECIPE_V2_KEYS | frozenset(
    {
        "product_timeframe_scope", "minimum_history_bars", "warmup_rule",
        "target_position_rule", "short_conditions", "exit_protection_intent",
        "example_data_requirements", "runnable_entry",
    }
)
_STRATEGY_RECIPE_V1_KEYS = frozenset(
    {
        "id", "name", "family", "description", "required_inputs", "signal_parameters",
        "cost_inputs", "risk_notes", "validation_notes",
    }
)
_STRATEGY_RECIPE_PARAMETER_KEYS = frozenset(
    {
        "name", "config_key", "default_value", "minimum_inclusive", "maximum_inclusive",
        "exclusive_less_than", "unit", "configurable", "description",
    }
)
_STRATEGY_RECIPE_PARAMETER_V1_KEYS = frozenset(
    {"name", "config_key", "default_value", "unit", "configurable", "description"}
)
_STRATEGY_RECIPE_FAMILIES = frozenset(
    {"trend", "mean_reversion", "breakout", "momentum", "grid", "arbitrage"}
)
_STRATEGY_RECIPE_MARKET_SCOPES = frozenset(
    {"single_instrument_ohlcv", "aligned_two_instrument_ohlcv"}
)


def _parse_builtin_strategy_recipes(value: Any) -> tuple[BuiltinStrategyRecipe, ...]:
    if (
        not isinstance(value, dict)
        or set(value) != {"schema_version", "recipes"}
        or type(value["schema_version"]) is not int
        or value["schema_version"] not in {1, 2, 3}
    ):
        raise ValueError("strategy recipe catalog has an invalid versioned envelope")
    schema_version = value["schema_version"]
    entries = value["recipes"]
    if not isinstance(entries, list) or not entries:
        raise ValueError("strategy recipe catalog must contain a non-empty recipe array")

    def text_tuple(entry: dict[str, Any], field_name: str, label: str) -> tuple[str, ...]:
        field_value = entry[field_name]
        if (
            not isinstance(field_value, list)
            or not field_value
            or any(not isinstance(item, str) or not item.strip() for item in field_value)
            or len(set(field_value)) != len(field_value)
        ):
            raise ValueError(f"{label}.{field_name} must be a non-empty unique string list")
        return tuple(field_value)

    recipes: list[BuiltinStrategyRecipe] = []
    names: set[str] = set()
    ids: set[str] = set()
    for index, entry in enumerate(entries):
        label = f"strategy recipe {index}"
        recipe_keys = (
            _STRATEGY_RECIPE_KEYS
            if schema_version == 3
            else _STRATEGY_RECIPE_V2_KEYS
            if schema_version == 2
            else _STRATEGY_RECIPE_V1_KEYS
        )
        if not isinstance(entry, dict) or set(entry) != recipe_keys:
            raise ValueError(f"{label} has an invalid field set")
        recipe_id, name, family, description = (
            entry["id"], entry["name"], entry["family"], entry["description"]
        )
        market_scope = entry["market_scope"] if schema_version >= 2 else None
        if (
            not isinstance(recipe_id, str) or not recipe_id.strip()
            or not isinstance(name, str) or not name.strip()
            or not isinstance(family, str) or family not in _STRATEGY_RECIPE_FAMILIES
            or not isinstance(description, str) or not description.strip()
            or (schema_version >= 2 and (
                not isinstance(market_scope, str)
                or market_scope not in _STRATEGY_RECIPE_MARKET_SCOPES
            ))
            or name in names or recipe_id in ids
        ):
            raise ValueError(f"{label} has invalid or duplicate identity fields")
        parameters = entry["signal_parameters"]
        if not isinstance(parameters, list):
            raise ValueError(f"{label}.signal_parameters must be an array")
        parsed_parameters: list[StrategyRecipeParameter] = []
        parameter_names: set[str] = set()
        config_keys: set[str] = set()
        for parameter_index, parameter in enumerate(parameters):
            parameter_label = f"{label}.signal_parameters[{parameter_index}]"
            parameter_keys = (
                _STRATEGY_RECIPE_PARAMETER_KEYS
                if schema_version >= 2
                else _STRATEGY_RECIPE_PARAMETER_V1_KEYS
            )
            if not isinstance(parameter, dict) or set(parameter) != parameter_keys:
                raise ValueError(f"{parameter_label} has an invalid field set")
            config_key = parameter["config_key"]
            default_value = parameter["default_value"]
            minimum_inclusive = parameter.get("minimum_inclusive")
            maximum_inclusive = parameter.get("maximum_inclusive")
            exclusive_less_than = parameter.get("exclusive_less_than")
            configurable = parameter["configurable"]
            if (
                not isinstance(parameter["name"], str) or not parameter["name"].strip()
                or (config_key is not None and (not isinstance(config_key, str) or not config_key.strip()))
                or type(default_value) is not int
                or (schema_version >= 2 and minimum_inclusive is not None
                    and type(minimum_inclusive) is not int)
                or (schema_version >= 2 and minimum_inclusive is not None
                    and minimum_inclusive > default_value)
                or (schema_version >= 2 and maximum_inclusive is not None
                    and type(maximum_inclusive) is not int)
                or (schema_version >= 2 and maximum_inclusive is not None
                    and maximum_inclusive < default_value)
                or (schema_version >= 2 and minimum_inclusive is not None
                    and maximum_inclusive is not None
                    and minimum_inclusive > maximum_inclusive)
                or (schema_version >= 2 and exclusive_less_than is not None and (
                    not isinstance(exclusive_less_than, str) or not exclusive_less_than.strip()
                ))
                or not isinstance(parameter["unit"], str) or not parameter["unit"].strip()
                or type(configurable) is not bool
                or configurable != (config_key is not None)
                or (schema_version >= 2 and configurable != (minimum_inclusive is not None))
                or (schema_version >= 2 and not configurable and (
                    maximum_inclusive is not None or exclusive_less_than is not None
                ))
                or not isinstance(parameter["description"], str) or not parameter["description"].strip()
                or parameter["name"] in parameter_names
            ):
                raise ValueError(f"{parameter_label} has invalid values")
            parameter_names.add(parameter["name"])
            if config_key is not None:
                if config_key in config_keys:
                    raise ValueError(f"{parameter_label}.config_key is duplicated")
                config_keys.add(config_key)
            parsed_parameters.append(
                StrategyRecipeParameter(
                    name=parameter["name"],
                    config_key=config_key,
                    default_value=default_value,
                    minimum_inclusive=minimum_inclusive,
                    maximum_inclusive=maximum_inclusive,
                    exclusive_less_than=exclusive_less_than,
                    unit=parameter["unit"],
                    configurable=configurable,
                    description=parameter["description"],
                )
            )
        if schema_version >= 2:
            parameters_by_name = {parameter.name: parameter for parameter in parsed_parameters}
            for parameter in parsed_parameters:
                other_name = parameter.exclusive_less_than
                if other_name is None:
                    continue
                other = parameters_by_name.get(other_name)
                if (
                    other is None
                    or other.name == parameter.name
                    or parameter.default_value >= other.default_value
                ):
                    raise ValueError(
                        f"{label}.signal_parameters contains an invalid relational bound"
                    )
        required_inputs = text_tuple(entry, "required_inputs", label)
        expected_input_count = 2 if market_scope == "aligned_two_instrument_ohlcv" else 1
        if schema_version >= 2 and len(required_inputs) != expected_input_count:
            raise ValueError(f"{label}.required_inputs do not match market_scope")
        minimum_history_bars = entry.get("minimum_history_bars")
        if schema_version == 3 and (
            type(minimum_history_bars) is not int or minimum_history_bars < 1
        ):
            raise ValueError(f"{label}.minimum_history_bars must be a positive integer")
        onboarding_text_fields = (
            "warmup_rule", "target_position_rule", "exit_protection_intent", "runnable_entry"
        )
        if schema_version == 3 and any(
            not isinstance(entry[field_name], str) or not entry[field_name].strip()
            for field_name in onboarding_text_fields
        ):
            raise ValueError(f"{label} has incomplete onboarding guidance")
        names.add(name)
        ids.add(recipe_id)
        recipes.append(
            BuiltinStrategyRecipe(
                id=recipe_id,
                name=name,
                family=family,
                description=description,
                market_scope=market_scope,
                # Empty v1 tuples mean the server did not provide these facts.
                market_suitability=(
                    text_tuple(entry, "market_suitability", label)
                    if schema_version >= 2
                    else ()
                ),
                required_inputs=required_inputs,
                signal_parameters=tuple(parsed_parameters),
                cost_inputs=text_tuple(entry, "cost_inputs", label),
                fee_slippage_assumptions=(
                    text_tuple(entry, "fee_slippage_assumptions", label)
                    if schema_version >= 2
                    else ()
                ),
                risk_notes=text_tuple(entry, "risk_notes", label),
                validation_notes=text_tuple(entry, "validation_notes", label),
                live_use_restrictions=(
                    text_tuple(entry, "live_use_restrictions", label)
                    if schema_version >= 2
                    else ()
                ),
                product_timeframe_scope=(
                    text_tuple(entry, "product_timeframe_scope", label)
                    if schema_version == 3
                    else ()
                ),
                minimum_history_bars=minimum_history_bars,
                warmup_rule=entry.get("warmup_rule"),
                target_position_rule=entry.get("target_position_rule"),
                short_conditions=(
                    text_tuple(entry, "short_conditions", label)
                    if schema_version == 3
                    else ()
                ),
                exit_protection_intent=entry.get("exit_protection_intent"),
                example_data_requirements=(
                    text_tuple(entry, "example_data_requirements", label)
                    if schema_version == 3
                    else ()
                ),
                runnable_entry=entry.get("runnable_entry"),
            )
        )
    return tuple(recipes)


@dataclass(frozen=True)
class BuiltinStrategySpec:
    kind: Literal[
        "sma_cross", "ema_cross", "macd", "rsi", "bollinger",
        "donchian_breakout", "momentum", "mean_reversion", "grid",
        "atr_trend", "keltner_trend", "vwap_reversion",
        "volatility_breakout", "pairs_arbitrage", "basis_arbitrage",
        "cross_venue_arbitrage", "spot_futures_arbitrage",
    ]
    strategy_id: str
    quantity_raw: int = 1_000_000_000
    target_notional_raw: int | None = None
    target_available_margin_bps: int | None = None
    target_volatility_bps: int | None = None
    target_kelly_fraction_bps: int | None = None
    kelly_lookback_bars: int | None = None
    fast_window: int = 5
    slow_window: int = 20
    period: int = 14
    threshold_bps: int = 100

    def to_dict(self) -> dict[str, Any]:
        return {key: value for key, value in asdict(self).items() if value is not None}


def list_builtin_strategies() -> tuple[BuiltinStrategyInfo, ...]:
    """List the authoritative Rust built-in strategies and their signal inputs."""
    try:
        value = json.loads(native.app_list_builtin_strategies())
        return _parse_builtin_strategy_catalog(value)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def list_builtin_strategy_recipes() -> tuple[BuiltinStrategyRecipe, ...]:
    """List versioned strategy recipes derived from the Rust defaults and constraints."""
    try:
        value = json.loads(native.app_list_builtin_strategy_recipes())
        return _parse_builtin_strategy_recipes(value)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


@dataclass(frozen=True)
class ProtectiveExitSpec:
    stop_loss_bps: int | None = None
    take_profit_bps: int | None = None
    trailing_stop_bps: int | None = None

    def to_dict(self) -> dict[str, Any]:
        return {key: value for key, value in asdict(self).items() if value is not None}


@dataclass(frozen=True)
class MakerTakerFeeSchedule:
    """Maker/taker rates, in basis points, consumed by the shared Rust fee model."""

    maker_fee_bps: int
    taker_fee_bps: int

    def to_dict(self) -> dict[str, int]:
        return asdict(self)


@dataclass(frozen=True)
class PortfolioStrategySpec:
    """One strategy's deterministic priority and reserved account capital."""

    priority: int
    reserved_capital_raw: int
    strategy: BuiltinStrategySpec
    reserved_capital_exact: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        result = {
            "priority": self.priority,
            "reserved_capital_raw": self.reserved_capital_raw,
            "strategy": self.strategy.to_dict(),
        }
        if self.reserved_capital_exact is not None:
            result["reserved_capital_exact"] = dict(self.reserved_capital_exact)
        return result


@dataclass(frozen=True)
class MultiMarketBacktestMarket:
    instrument: str
    bars_path: str
    priority: int
    strategies: tuple[PortfolioStrategySpec, ...]
    dataset_manifest_path: str | None = None
    market_spec: TradingInstrumentSpec | dict[str, Any] | None = None
    fee_schedule: MakerTakerFeeSchedule | dict[str, Any] | None = None
    order_policy: OrderPolicy | dict[str, Any] | None = None
    margin_model: BacktestMarginConfig | dict[str, Any] | None = None
    funding_bps: int = 0
    funding_events: tuple[FundingRateEvent | dict[str, Any], ...] = ()
    asset_class: str | None = None

    def to_dict(self) -> dict[str, Any]:
        value: dict[str, Any] = {
            "instrument": self.instrument,
            "bars_path": self.bars_path,
            "priority": self.priority,
            "strategies": [strategy.to_dict() for strategy in self.strategies],
        }
        if self.dataset_manifest_path is not None:
            value["dataset_manifest_path"] = self.dataset_manifest_path
        if self.asset_class is not None:
            value["asset_class"] = self.asset_class
        for key in ("market_spec", "fee_schedule", "order_policy", "margin_model"):
            item = getattr(self, key)
            if item is not None:
                value[key] = item.to_dict() if hasattr(item, "to_dict") else dict(item)
        if self.funding_bps:
            value["funding_bps"] = self.funding_bps
        if self.funding_events:
            value["funding_events"] = [
                event.to_dict() if hasattr(event, "to_dict") else dict(event)
                for event in self.funding_events
            ]
        return value


@dataclass(frozen=True)
class MultiMarketBacktestSpec:
    run_id: str
    account_id: str
    settlement_currency: str
    initial_cash_raw: int
    output_dir: str
    markets: tuple[MultiMarketBacktestMarket, ...]
    seed: int = 0
    schema_version: int = 1
    initial_cash_exact: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        if self.schema_version not in (1, 2):
            raise ValueError("MultiMarketBacktestSpec schema_version must be 1 or 2")
        if (self.schema_version == 1 and self.initial_cash_exact is not None) or (
            self.schema_version == 2 and self.initial_cash_exact is None
        ):
            raise ValueError("initial_cash_exact must be present only for MultiMarketBacktestSpec schema_version=2")
        value = {
            "schema_version": self.schema_version,
            "run_id": self.run_id,
            "account_id": self.account_id,
            "settlement_currency": self.settlement_currency,
            "initial_cash_raw": self.initial_cash_raw,
            "seed": self.seed,
            "output_dir": self.output_dir,
            "markets": [market.to_dict() for market in self.markets],
        }
        if self.initial_cash_exact is not None:
            coefficient = self.initial_cash_exact.get("coefficient")
            scale = self.initial_cash_exact.get("scale")
            if (
                not isinstance(coefficient, str)
                or not coefficient.isdigit()
                or int(coefficient) <= 0
                or coefficient != str(int(coefficient))
                or not isinstance(scale, int)
                or isinstance(scale, bool)
                or not 0 <= scale <= 18
            ):
                raise ValueError("initial_cash_exact must contain a positive coefficient and scale 0..18")
            projected = (
                int(coefficient) * 10 ** (9 - scale)
                if scale <= 9
                else int(coefficient) // 10 ** (scale - 9)
            )
            if projected != self.initial_cash_raw:
                raise ValueError("initial_cash_raw must equal initial_cash_exact's toward-zero 1e-9 projection")
            value["initial_cash_exact"] = dict(self.initial_cash_exact)
        return value


@dataclass(frozen=True)
class JointBacktestAccount:
    exchange_id: str
    account_id: str
    initial_cash_raw: int
    markets: tuple[MultiMarketBacktestMarket, ...]

    def to_dict(self) -> dict[str, Any]:
        return {
            "exchange_id": self.exchange_id,
            "account_id": self.account_id,
            "initial_cash_raw": self.initial_cash_raw,
            "markets": [market.to_dict() for market in self.markets],
        }


@dataclass(frozen=True)
class MultiAccountJointBacktestSpec:
    run_id: str
    settlement_currency: str
    output_dir: str
    accounts: tuple[JointBacktestAccount, ...]
    seed: int = 0
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "run_id": self.run_id,
            "settlement_currency": self.settlement_currency,
            "seed": self.seed,
            "output_dir": self.output_dir,
            "accounts": [account.to_dict() for account in self.accounts],
        }


@dataclass(frozen=True)
class MultiMarketDepthBacktestMarket:
    instrument: str
    depth_path: str
    priority: int
    market_spec: TradingInstrumentSpec | dict[str, Any]
    fee_bps: int = 0
    latency_snapshots: int = 0
    queue_position_bps: int = 0
    market_impact_bps: int = 0
    strategy: BuiltinStrategySpec = field(default_factory=lambda: BuiltinStrategySpec("sma_cross", "strategy"))
    order_policy: OrderPolicy | dict[str, Any] | None = None
    data_tier: str | None = None
    dataset_manifest_path: str | None = None
    queue_position_model: QueuePositionDisabled | QueuePositionFifoVolumeEstimate | dict[str, Any] | None = None
    funding_bps: int = 0
    funding_events: tuple[FundingRateEvent | dict[str, Any], ...] = ()

    def to_dict(self) -> dict[str, Any]:
        value: dict[str, Any] = {
            "instrument": self.instrument,
            "depth_path": self.depth_path,
            "priority": self.priority,
            "market_spec": self.market_spec.to_dict() if hasattr(self.market_spec, "to_dict") else dict(self.market_spec),
            "fee_bps": self.fee_bps,
            "latency_snapshots": self.latency_snapshots,
            "queue_position_bps": self.queue_position_bps,
            "market_impact_bps": self.market_impact_bps,
            "strategy": self.strategy.to_dict(),
        }
        if self.dataset_manifest_path is not None:
            value["dataset_manifest_path"] = self.dataset_manifest_path
        if self.queue_position_model is not None:
            value["queue_position_model"] = (
                self.queue_position_model.to_dict()
                if hasattr(self.queue_position_model, "to_dict")
                else dict(self.queue_position_model)
            )
        if self.order_policy is not None:
            value["order_policy"] = self.order_policy.to_dict() if hasattr(self.order_policy, "to_dict") else dict(self.order_policy)
        if self.data_tier is not None:
            value["data_tier"] = self.data_tier
        if self.funding_bps:
            value["funding_bps"] = self.funding_bps
        if self.funding_events:
            value["funding_events"] = [
                event.to_dict() if hasattr(event, "to_dict") else dict(event)
                for event in self.funding_events
            ]
        return value


@dataclass(frozen=True)
class MultiMarketDepthBacktestSpec:
    run_id: str
    account_id: str
    settlement_currency: str
    initial_cash_raw: int
    output_dir: str
    markets: tuple[MultiMarketDepthBacktestMarket, ...]
    schema_version: int = 1
    initial_cash_exact: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        if self.schema_version not in {1, 2}:
            raise ValueError("MultiMarketDepthBacktestSpec schema_version must be 1 or 2")
        if (self.schema_version == 1 and self.initial_cash_exact is not None) or (
            self.schema_version == 2 and self.initial_cash_exact is None
        ):
            raise ValueError("initial_cash_exact must be present only for MultiMarketDepthBacktestSpec schema_version=2")
        if self.initial_cash_exact is None:
            if self.initial_cash_raw <= 0:
                raise ValueError("initial_cash_raw must be positive for schema_version=1")
        else:
            exact = self.initial_cash_exact
            coefficient = exact.get("coefficient")
            scale = exact.get("scale")
            if (
                set(exact) != {"coefficient", "scale"}
                or not isinstance(coefficient, str)
                or not coefficient.isascii()
                or not coefficient.isdecimal()
                or str(int(coefficient)) != coefficient
                or int(coefficient) <= 0
                or isinstance(scale, bool)
                or not isinstance(scale, int)
                or not 0 <= scale <= 18
            ):
                raise ValueError("initial_cash_exact must contain a positive coefficient and scale 0..18")
            projected = (
                int(coefficient) * 10 ** (9 - scale)
                if scale <= 9
                else int(coefficient) // 10 ** (scale - 9)
            )
            if projected != self.initial_cash_raw:
                raise ValueError("initial_cash_raw must equal initial_cash_exact's toward-zero 1e-9 projection")
        value = {
            "schema_version": self.schema_version,
            "run_id": self.run_id,
            "account_id": self.account_id,
            "settlement_currency": self.settlement_currency,
            "initial_cash_raw": self.initial_cash_raw,
            "output_dir": self.output_dir,
            "markets": [market.to_dict() for market in self.markets],
        }
        if self.initial_cash_exact is not None:
            value["initial_cash_exact"] = dict(self.initial_cash_exact)
        return value


@dataclass(frozen=True)
class MultiMarketDepthBacktestOutcome:
    run_id: str
    account_id: str
    spec_fingerprint: str
    data_fingerprint: str
    shared_result_hash: str
    markets_total: int
    successful_fills: int
    pending_orders: int
    equity_points: int
    final_equity_raw: int
    return_bps: int
    max_drawdown_bps: int
    artifact_path: str
    execution_models: dict[str, dict[str, Any]] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketDepthBacktestOutcome":
        return cls(**value)


@dataclass(frozen=True)
class PortfolioBacktestConfig:
    """Additional same-account single-leg strategies in a deterministic Bar or depth run."""

    primary_priority: int
    primary_reserved_capital_raw: int
    additional_strategies: tuple[PortfolioStrategySpec, ...]
    primary_reserved_capital_exact: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        result = {
            "primary_priority": self.primary_priority,
            "primary_reserved_capital_raw": self.primary_reserved_capital_raw,
            "additional_strategies": [
                member.to_dict() for member in self.additional_strategies
            ],
        }
        if self.primary_reserved_capital_exact is not None:
            result["primary_reserved_capital_exact"] = dict(
                self.primary_reserved_capital_exact
            )
        return result


@dataclass(frozen=True)
class BacktestMarginTier:
    max_notional: int
    initial_bp: int
    maintenance_bp: int
    max_leverage: int | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            key: value
            for key, value in asdict(self).items()
            if value is not None
        }


@dataclass(frozen=True)
class BacktestNoMargin:
    kind: Literal["no_margin"] = "no_margin"

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class BacktestLeverageMargin:
    leverage: int
    maintenance_bp: int
    kind: Literal["leverage"] = "leverage"

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class BacktestTieredMargin:
    tiers: tuple[BacktestMarginTier, ...]
    kind: Literal["tiers"] = "tiers"

    def to_dict(self) -> dict[str, Any]:
        return {"kind": self.kind, "tiers": [tier.to_dict() for tier in self.tiers]}


BacktestMarginConfig = BacktestNoMargin | BacktestLeverageMargin | BacktestTieredMargin


@dataclass(frozen=True)
class BacktestExecutionCostRules:
    name: str
    maker_bp: int
    taker_bp: int
    latency_base_ns: int = 0
    latency_insert_ns: int = 0

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class BacktestRiskRules:
    version: str = "runtime-risk-v1"
    max_qty_raw: int | None = None
    max_notional_raw: int | None = None
    no_short: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            key: value
            for key, value in asdict(self).items()
            if value is not None
        }


class _AshareCorporateActionOptional(TypedDict, total=False):
    announcement_ts: int | None
    record_ts: int | None
    payment_ts: int | None
    subscription_start_ts: int | None
    subscription_end_ts: int | None
    action_type: Literal[
            "cash_dividend",
            "bonus_share",
            "capital_transfer",
            "rights_issue",
            "rights_issue_expiry",
            "new_share_issue",
            "repurchase",
            "convertible_bond_issue",
            "convertible_bond_interest",
            "convertible_bond_redemption",
            "convertible_bond_call",
            "convertible_bond_put",
            "convertible_bond_conversion",
            "suspension",
            "capital_change",
            "unknown",
    ]
    cash_dividend_raw: int
    split_num: int
    split_den: int
    rights_issue_price_raw: int
    rights_issue_ratio_num: int
    rights_issue_ratio_den: int
    issue_price_raw: int
    conversion_price_raw: int
    conversion_ratio_num: int
    conversion_ratio_den: int
    rights_instrument: str | None
    subscription_qty_raw: int
    rights_expiry_qty_raw: int
    repurchase_qty_raw: int
    repurchase_price_raw: int
    convertible_bond_instrument: str | None
    conversion_target_instrument: str | None
    conversion_qty_raw: int
    conversion_target_qty_raw: int
    interest_per_bond_raw: int
    settlement_qty_raw: int
    settlement_price_raw: int
    issuer_total_shares_raw: int
    issuer_free_float_shares_raw: int | None
    source: str
    published_at_ms: int | None
    raw_payload: Any | None


class AshareCorporateActionEvent(_AshareCorporateActionOptional):
    ts: int


class AshareBacktestRules(TypedDict, total=False):
    enabled: bool
    board: Literal["main", "chi_next", "star", "beijing", "etf", "st"]
    t_plus_one: bool
    lot_size: int
    allow_odd_lot_sell: bool
    limit_up_bp: int
    limit_down_bp: int
    price_tick: int
    commission_bp: int
    min_commission: int
    stamp_duty_bp: int
    transfer_fee_bp: int
    trading_timestamps: list[int]
    trading_days: list[int]
    session_windows: list[tuple[int, int]]
    halted_timestamps: list[int]
    previous_close_raw: dict[int, int]
    corporate_actions: list[AshareCorporateActionEvent]


@dataclass(frozen=True)
class BacktestSpec:
    run_id: str
    instrument: str
    bars_path: str
    settlement_currency: str
    initial_cash_raw: int
    output_dir: str
    strategy: BuiltinStrategySpec
    seed: int = 0
    schema_version: int = 1
    initial_cash_exact: dict[str, Any] | None = None
    protective_exit: ProtectiveExitSpec | dict[str, Any] | None = None
    account_id: str | None = None
    market_spec: TradingInstrumentSpec | dict[str, Any] | None = None
    fee_schedule: MakerTakerFeeSchedule | dict[str, int] | None = None
    portfolio: PortfolioBacktestConfig | dict[str, Any] | None = None
    margin_model: BacktestMarginConfig | dict[str, Any] | None = None
    execution_cost_rules: BacktestExecutionCostRules | dict[str, Any] | None = None
    ashare_rules: AshareBacktestRules | dict[str, Any] | None = None
    fill_model: Literal["next_bar_open", "best_price", "one_tick_slippage"] | None = None
    max_bar_volume_participation_bps: int | None = None
    risk_rules: BacktestRiskRules | dict[str, Any] | None = None
    allow_short: bool | None = None
    asset_class: str | None = None

    def to_dict(self) -> dict[str, Any]:
        if self.schema_version not in (1, 2):
            raise ValueError("BacktestSpec schema_version must be 1 or 2")
        if self.initial_cash_exact is not None and self.schema_version != 2:
            raise ValueError("initial_cash_exact requires BacktestSpec schema_version=2")
        if self.schema_version == 2 and self.initial_cash_exact is None:
            raise ValueError("BacktestSpec schema_version=2 requires initial_cash_exact")
        value = {key: item for key, item in asdict(self).items() if item is not None}
        value["strategy"] = self.strategy.to_dict()
        if isinstance(self.protective_exit, ProtectiveExitSpec):
            value["protective_exit"] = self.protective_exit.to_dict()
        if isinstance(self.market_spec, TradingInstrumentSpec):
            value["market_spec"] = self.market_spec.to_dict()
        if isinstance(self.fee_schedule, MakerTakerFeeSchedule):
            value["fee_schedule"] = self.fee_schedule.to_dict()
        if isinstance(self.portfolio, PortfolioBacktestConfig):
            value["portfolio"] = self.portfolio.to_dict()
        for key in ("margin_model", "execution_cost_rules", "risk_rules"):
            nested = getattr(self, key)
            if nested is not None and hasattr(nested, "to_dict"):
                value[key] = nested.to_dict()
        return value


@dataclass(frozen=True)
class MultiAccountBacktestSpec:
    """A bounded batch of isolated account backtests sharing one settlement currency."""

    batch_id: str
    runs: tuple[BacktestSpec, ...]
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "batch_id": self.batch_id,
            "runs": [run.to_dict() for run in self.runs],
        }


@dataclass(frozen=True)
class MultiAccountRunResult:
    account_id: str
    outcome: BacktestOutcome | None
    error_json: str | None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiAccountRunResult":
        outcome = value.get("outcome")
        return cls(
            account_id=value["account_id"],
            outcome=BacktestOutcome.from_dict(outcome) if outcome else None,
            error_json=value.get("error_json"),
        )


@dataclass(frozen=True)
class MultiAccountBacktestResult:
    batch_id: str
    settlement_currency: str
    spec_fingerprint: str
    runs: tuple[MultiAccountRunResult, ...]
    summary: dict[str, Any]
    run_manifest: dict[str, Any] | None = None
    schema_version: int = 1

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiAccountBacktestResult":
        return cls(
            batch_id=value["batch_id"],
            settlement_currency=value["settlement_currency"],
            spec_fingerprint=value["spec_fingerprint"],
            runs=tuple(MultiAccountRunResult.from_dict(item) for item in value["runs"]),
            summary=dict(value["summary"]),
            run_manifest=(dict(value["run_manifest"]) if value.get("run_manifest") is not None else None),
            schema_version=int(value.get("schema_version", 1)),
        )


@dataclass(frozen=True)
class MultiAccountDepthBacktestSpec:
    """Bounded independent Tick/OrderBook runs using the shared Rust depth kernel."""

    batch_id: str
    runs: tuple[DepthBacktestSpec, ...]
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "batch_id": self.batch_id,
            "runs": [run.to_dict() for run in self.runs],
        }


@dataclass(frozen=True)
class MultiAccountDepthRunResult:
    account_id: str
    outcome: "DepthBacktestOutcome | None"
    error_json: str | None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiAccountDepthRunResult":
        outcome = value.get("outcome")
        return cls(
            account_id=value["account_id"],
            outcome=DepthBacktestOutcome.from_dict(outcome) if outcome else None,
            error_json=value.get("error_json"),
        )


@dataclass(frozen=True)
class MultiAccountDepthBacktestResult:
    batch_id: str
    settlement_currency: str
    spec_fingerprint: str
    runs: tuple[MultiAccountDepthRunResult, ...]
    summary: dict[str, Any]
    run_manifest: dict[str, Any] | None = None
    schema_version: int = 1
    result_kind: str = "multi_account_depth"

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiAccountDepthBacktestResult":
        return cls(
            batch_id=value["batch_id"],
            settlement_currency=value["settlement_currency"],
            spec_fingerprint=value["spec_fingerprint"],
            runs=tuple(MultiAccountDepthRunResult.from_dict(item) for item in value["runs"]),
            summary=dict(value["summary"]),
            run_manifest=(dict(value["run_manifest"]) if value.get("run_manifest") is not None else None),
            schema_version=int(value.get("schema_version", 1)),
            result_kind=str(value.get("result_kind", "multi_account_depth")),
        )


@dataclass(frozen=True)
class DatasetVerdict:
    dataset_id: str
    instrument: str
    rows: int
    content_fingerprint: str
    usable: bool
    gaps: tuple[str, ...] = field(default_factory=tuple)

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "DatasetVerdict":
        return cls(**{**value, "gaps": tuple(value.get("gaps", ()))})


@dataclass(frozen=True)
class BacktestPreflightCheckV1:
    id: str
    status: Literal["ready", "blocked", "not_applicable"]
    detail: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> BacktestPreflightCheckV1:
        value = _preflight_object(
            value,
            required={"id", "status"},
            optional={"detail"},
            label="backtest preflight check",
        )
        check_id = value["id"]
        status = value["status"]
        detail = value.get("detail")
        if type(check_id) is not str:
            raise ValueError("backtest preflight check id must be a string")
        if detail is not None and type(detail) is not str:
            raise ValueError("backtest preflight check detail must be a string or null")
        if type(status) is not str:
            raise ValueError(f"invalid backtest preflight status: {status!r}")
        if status not in {"ready", "blocked", "not_applicable"}:
            raise ValueError(f"invalid backtest preflight status: {status!r}")
        return cls(id=check_id, status=status, detail=detail)


@dataclass(frozen=True)
class BacktestPreflightDataV1:
    instrument: str
    rows: int
    content_fingerprint: str
    usable: bool
    gaps: tuple[str, ...] = field(default_factory=tuple)
    first_ts: int | None = None
    last_ts: int | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> BacktestPreflightDataV1:
        value = _preflight_object(
            value,
            required={"instrument", "rows", "content_fingerprint", "usable", "gaps"},
            optional={"first_ts", "last_ts"},
            label="backtest preflight data",
        )
        instrument = value["instrument"]
        fingerprint = value["content_fingerprint"]
        usable = value["usable"]
        gaps = value["gaps"]
        if type(instrument) is not str:
            raise ValueError("backtest preflight data instrument must be a string")
        if type(fingerprint) is not str:
            raise ValueError("backtest preflight data content_fingerprint must be a string")
        if type(usable) is not bool:
            raise ValueError("backtest preflight data usable must be a boolean")
        if not isinstance(gaps, list) or any(type(item) is not str for item in gaps):
            raise ValueError("backtest preflight data gaps must be an array of strings")
        if usable != (len(gaps) == 0):
            raise ValueError("backtest preflight data usable flag disagrees with dataset gaps")
        first_ts = value.get("first_ts")
        last_ts = value.get("last_ts")
        for field_name, timestamp in (("first_ts", first_ts), ("last_ts", last_ts)):
            if timestamp is not None and (
                type(timestamp) is not int or not 0 <= timestamp <= (1 << 64) - 1
            ):
                raise ValueError(f"backtest preflight data {field_name} must be a u64 or null")
        if first_ts is not None and last_ts is not None and first_ts > last_ts:
            raise ValueError("backtest preflight data first_ts must not be after last_ts")
        return cls(
            instrument=instrument,
            rows=_preflight_u64(value["rows"], "backtest preflight data rows"),
            content_fingerprint=fingerprint,
            usable=usable,
            gaps=tuple(gaps),
            first_ts=first_ts,
            last_ts=last_ts,
        )


@dataclass(frozen=True)
class BacktestPreflightResultV1:
    schema_version: int
    run_id: str
    instrument: str
    ready: bool
    data: BacktestPreflightDataV1
    checks: tuple[BacktestPreflightCheckV1, ...]
    limitations: tuple[str, ...]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> BacktestPreflightResultV1:
        value = _preflight_object(
            value,
            required={"schema_version", "run_id", "instrument", "ready", "data", "checks", "limitations"},
            optional=set(),
            label="backtest preflight result",
        )
        version = value["schema_version"]
        run_id = value["run_id"]
        instrument = value["instrument"]
        ready = value["ready"]
        checks_value = value["checks"]
        limitations = value["limitations"]
        if type(version) is not int:
            raise ValueError("backtest preflight schema_version must be an integer")
        if version != 1:
            raise ValueError(f"unsupported backtest preflight schema version: {version}")
        if type(run_id) is not str or type(instrument) is not str:
            raise ValueError("backtest preflight run_id and instrument must be strings")
        if type(ready) is not bool:
            raise ValueError("backtest preflight ready must be a boolean")
        if not isinstance(checks_value, list):
            raise ValueError("backtest preflight checks must be an array")
        if not isinstance(limitations, list) or any(type(item) is not str for item in limitations):
            raise ValueError("backtest preflight limitations must be an array of strings")
        checks = tuple(BacktestPreflightCheckV1.from_dict(item) for item in checks_value)
        if ready != all(check.status != "blocked" for check in checks):
            raise ValueError("backtest preflight ready flag disagrees with its checks")
        return cls(
            schema_version=version,
            run_id=run_id,
            instrument=instrument,
            ready=ready,
            data=BacktestPreflightDataV1.from_dict(value["data"]),
            checks=checks,
            limitations=tuple(limitations),
        )


def _preflight_object(
    value: Any,
    *,
    required: set[str],
    optional: set[str],
    label: str,
) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise ValueError(f"{label} must be an object")
    keys = set(value)
    if any(type(key) is not str for key in keys):
        raise ValueError(f"{label} object keys must be strings")
    missing = required - keys
    unknown = keys - required - optional
    if missing or unknown:
        raise ValueError(
            f"{label} fields are invalid; missing={sorted(missing)}, unknown={sorted(unknown)}"
        )
    return value


def _preflight_u64(value: Any, label: str) -> int:
    if type(value) is not int or not 0 <= value <= (1 << 64) - 1:
        raise ValueError(f"{label} must be a u64")
    return value


@dataclass(frozen=True)
class BacktestOutcome:
    run_id: str
    instrument: str
    result_hash: str
    data_fingerprint: str
    fills: int
    equity_points: int
    return_bps: int
    max_drawdown_bps: int
    artifacts: dict[str, str]
    account_id: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "BacktestOutcome":
        return cls(**value)


@dataclass(frozen=True)
class VerificationResult:
    run_id: str
    result_hash: str
    data_fingerprint: str
    verified: bool
    checks: tuple[str, ...]
    mismatches: tuple[str, ...]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "VerificationResult":
        return cls(
            **{
                **value,
                "checks": tuple(value.get("checks", ())),
                "mismatches": tuple(value.get("mismatches", ())),
            }
        )


@dataclass(frozen=True)
class ComparedRun:
    run_id: str
    instrument: str
    data_fingerprint: str
    result_hash: str
    return_bps: int
    max_drawdown_bps: int

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class CompareRunsSpec:
    runs: tuple[ComparedRun, ...]
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {"schema_version": self.schema_version, "runs": [run.to_dict() for run in self.runs]}


@dataclass(frozen=True)
class ComparedRunResult:
    rank: int
    run: ComparedRun

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ComparedRunResult":
        return cls(rank=value["rank"], run=ComparedRun(**value["run"]))


@dataclass(frozen=True)
class CompareRunsResult:
    schema_version: int
    instrument: str
    data_fingerprint: str
    runs: tuple[ComparedRunResult, ...]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "CompareRunsResult":
        return cls(
            schema_version=value["schema_version"],
            instrument=value["instrument"],
            data_fingerprint=value["data_fingerprint"],
            runs=tuple(ComparedRunResult.from_dict(item) for item in value["runs"]),
        )


@dataclass(frozen=True)
class ExperimentParameterSpace:
    name: Literal[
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
    ]
    values: tuple[int, ...]

    def to_dict(self) -> dict[str, Any]:
        return {"name": self.name, "values": list(self.values)}


@dataclass(frozen=True)
class CallbackParameterSpace:
    """Numeric parameter domain passed to a user strategy factory."""

    name: str
    values: tuple[int, ...]

    def to_dict(self) -> dict[str, Any]:
        return {"name": self.name, "values": list(self.values)}


@dataclass(frozen=True)
class ExperimentParameterRange:
    """Inclusive stepped integer domain used by adaptive single-strategy search."""

    name: str
    min: int
    max: int
    step: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {"name": self.name, "min": self.min, "max": self.max, "step": self.step}


@dataclass(frozen=True)
class ExperimentSplitPlan:
    """Training/test split in bar indices with optional purge/embargo gaps."""

    train_bars: int
    test_bars: int
    walk_forward: bool = False
    step_bars: int = 0
    purge_bars: int = 0
    embargo_bars: int = 0

    def to_dict(self) -> dict[str, Any]:
        return {
            "train_bars": self.train_bars,
            "test_bars": self.test_bars,
            "walk_forward": self.walk_forward,
            "step_bars": self.step_bars,
            **({"purge_bars": self.purge_bars} if self.purge_bars else {}),
            **({"embargo_bars": self.embargo_bars} if self.embargo_bars else {}),
        }


@dataclass(frozen=True)
class ExperimentEarlyPruningPlan:
    min_training_bars: int

    def to_dict(self) -> dict[str, Any]:
        return {"min_training_bars": self.min_training_bars}


@dataclass(frozen=True)
class ExperimentSearchPlan:
    algorithm: Literal["random", "tpe", "tpe_kde", "pareto_tpe"]
    seed: int
    budget: int
    max_training_drawdown_bps: int | None = None
    fold_local_search: bool = False
    continuous_parameter_space: tuple[ExperimentParameterRange, ...] = ()
    early_pruning: ExperimentEarlyPruningPlan | None = None
    robustness_subwindows: int | None = None
    minimum_training_robustness_score_bps: int | None = None
    neighborhood_radius: int | None = None

    def to_dict(self) -> dict[str, Any]:
        value = {"algorithm": self.algorithm, "seed": self.seed, "budget": self.budget}
        if self.max_training_drawdown_bps is not None:
            value["max_training_drawdown_bps"] = self.max_training_drawdown_bps
        if self.fold_local_search:
            value["fold_local_search"] = True
        if self.neighborhood_radius is not None:
            value["neighborhood_radius"] = self.neighborhood_radius
        if self.continuous_parameter_space:
            value["continuous_parameter_space"] = [
                dimension.to_dict() for dimension in self.continuous_parameter_space
            ]
        if self.early_pruning is not None:
            value["early_pruning"] = self.early_pruning.to_dict()
        if self.robustness_subwindows is not None:
            value["robustness_subwindows"] = self.robustness_subwindows
        if self.minimum_training_robustness_score_bps is not None:
            value["minimum_training_robustness_score_bps"] = self.minimum_training_robustness_score_bps
        return value


@dataclass(frozen=True)
class ExecutionCostSensitivityScenario:
    name: str
    fill_model: Literal["next_bar_open", "best_price", "one_tick_slippage"]
    execution_cost_rules: BacktestExecutionCostRules | dict[str, Any] | None = None
    ashare_rules: AshareBacktestRules | dict[str, Any] | None = None
    max_training_return_degradation_bps: int | None = None
    max_neighborhood_training_return_degradation_bps: int | None = None

    def to_dict(self) -> dict[str, Any]:
        rules = self.execution_cost_rules
        value = {"name": self.name, "fill_model": self.fill_model}
        if rules is not None:
            value["execution_cost_rules"] = rules.to_dict() if hasattr(rules, "to_dict") else dict(rules)
        if self.ashare_rules is not None:
            value["ashare_rules"] = dict(self.ashare_rules)
        if self.max_training_return_degradation_bps is not None:
            value["max_training_return_degradation_bps"] = self.max_training_return_degradation_bps
        if self.max_neighborhood_training_return_degradation_bps is not None:
            value["max_neighborhood_training_return_degradation_bps"] = (
                self.max_neighborhood_training_return_degradation_bps
            )
        return value


@dataclass(frozen=True)
class ExperimentSearchTrial:
    ordinal: int
    proposal: str
    parameters: dict[str, int]
    training_score_bps: int | None
    training_max_drawdown_bps: int | None = None
    training_robustness_score_bps: int | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentSearchTrial":
        return cls(
            ordinal=value["ordinal"],
            proposal=value["proposal"],
            parameters={key: int(item) for key, item in value["parameters"].items()},
            training_score_bps=value.get("training_score_bps"),
            training_max_drawdown_bps=value.get("training_max_drawdown_bps"),
            training_robustness_score_bps=value.get("training_robustness_score_bps"),
        )


@dataclass(frozen=True)
class ExperimentSearchReport:
    algorithm: Literal["random", "tpe", "tpe_kde", "pareto_tpe"]
    seed: int
    budget: int
    trials: tuple[ExperimentSearchTrial, ...]
    objective: Literal["return", "pareto_return_drawdown"] = "return"
    neighborhood: "ExperimentNeighborhoodReport | None" = None
    max_training_drawdown_bps: int | None = None
    early_pruning: ExperimentEarlyPruningPlan | None = None
    robustness_subwindows: int | None = None
    minimum_training_robustness_score_bps: int | None = None
    cost_robustness_passed: bool | None = None
    neighborhood_cost_robustness_passed: bool | None = None
    fold_searches: tuple["ExperimentFoldSearchReport", ...] = ()

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentSearchReport":
        return cls(
            algorithm=value["algorithm"],
            seed=value["seed"],
            budget=value["budget"],
            trials=tuple(ExperimentSearchTrial.from_dict(item) for item in value["trials"]),
            objective=value.get("objective", "return"),
            neighborhood=(
                ExperimentNeighborhoodReport.from_dict(value["neighborhood"])
                if value.get("neighborhood") is not None
                else None
            ),
            max_training_drawdown_bps=value.get("max_training_drawdown_bps"),
            early_pruning=(
                ExperimentEarlyPruningPlan(**value["early_pruning"])
                if value.get("early_pruning") is not None
                else None
            ),
            robustness_subwindows=value.get("robustness_subwindows"),
            minimum_training_robustness_score_bps=value.get("minimum_training_robustness_score_bps"),
            cost_robustness_passed=value.get("cost_robustness_passed"),
            neighborhood_cost_robustness_passed=value.get("neighborhood_cost_robustness_passed"),
            fold_searches=tuple(
                ExperimentFoldSearchReport.from_dict(item)
                for item in value.get("fold_searches", ())
            ),
        )


@dataclass(frozen=True)
class ExperimentNeighborhoodReport:
    center_ordinal: int
    center_parameters: dict[str, int]
    radius: int
    possible_neighbors: int
    evaluated_neighbors: int
    successful_neighbors: int
    failed_neighbors: int
    mean_training_score_bps: int | None
    min_training_score_bps: int | None
    max_training_score_bps: int | None
    assessment: Literal[
        "incomplete_neighborhood",
        "no_neighbors",
        "no_successful_neighbors",
        "stable_positive",
        "fragile_positive",
        "drawdown_budget_exceeded",
        "drawdown_budget_unverified",
        "no_positive_training_edge",
    ] | None = None
    drawdown_budget_bps: int | None = None
    center_drawdown_bps: int | None = None
    max_neighbor_drawdown_bps: int | None = None
    drawdown_budget_exceeded_neighbors: int = 0
    drawdown_budget_unverified_neighbors: int = 0

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentNeighborhoodReport":
        return cls(
            center_ordinal=value["center_ordinal"],
            center_parameters={key: int(item) for key, item in value["center_parameters"].items()},
            radius=value["radius"],
            possible_neighbors=value["possible_neighbors"],
            evaluated_neighbors=value["evaluated_neighbors"],
            successful_neighbors=value["successful_neighbors"],
            failed_neighbors=value["failed_neighbors"],
            mean_training_score_bps=value.get("mean_training_score_bps"),
            min_training_score_bps=value.get("min_training_score_bps"),
            max_training_score_bps=value.get("max_training_score_bps"),
            assessment=value.get("assessment"),
            drawdown_budget_bps=value.get("drawdown_budget_bps"),
            center_drawdown_bps=value.get("center_drawdown_bps"),
            max_neighbor_drawdown_bps=value.get("max_neighbor_drawdown_bps"),
            drawdown_budget_exceeded_neighbors=value.get("drawdown_budget_exceeded_neighbors", 0),
            drawdown_budget_unverified_neighbors=value.get("drawdown_budget_unverified_neighbors", 0),
        )


@dataclass(frozen=True)
class RunExperimentSpec:
    experiment_id: str
    base: BacktestSpec
    parameter_space: tuple[ExperimentParameterSpace, ...]
    schema_version: int = 1
    split_plan: ExperimentSplitPlan | None = None
    baselines: tuple[Literal["buy-and-hold", "zero-signal", "none"], ...] = ()
    strategy_kinds: tuple[str, ...] = ()
    search: ExperimentSearchPlan | None = None
    cost_sensitivity: tuple[ExecutionCostSensitivityScenario, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        value = {
            "schema_version": self.schema_version,
            "experiment_id": self.experiment_id,
            "base": self.base.to_dict(),
            "parameter_space": [dimension.to_dict() for dimension in self.parameter_space],
        }
        # Match Rust's skip_serializing_if so callers upgrading the typed SDK do not change
        # fingerprints for legacy experiment documents.
        if self.split_plan is not None:
            value["split_plan"] = self.split_plan.to_dict()
        if self.baselines:
            value["baselines"] = list(self.baselines)
        if self.strategy_kinds:
            value["strategy_kinds"] = sorted(self.strategy_kinds)
        if self.search is not None:
            value["search"] = self.search.to_dict()
        if self.cost_sensitivity:
            value["cost_sensitivity"] = [scenario.to_dict() for scenario in self.cost_sensitivity]
        return value


@dataclass(frozen=True)
class RunMultiLegExperimentSpec:
    experiment_id: str
    base: MultiLegBacktestSpec
    parameter_space: tuple[ExperimentParameterSpace, ...]
    schema_version: int = 1
    strategy_kinds: tuple[str, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        value = {
            "schema_version": self.schema_version,
            "experiment_id": self.experiment_id,
            "base": self.base.to_dict(),
            "parameter_space": [dimension.to_dict() for dimension in self.parameter_space],
        }
        if self.strategy_kinds:
            value["strategy_kinds"] = sorted(self.strategy_kinds)
        return value


@dataclass(frozen=True)
class RunMultiMarketExperimentSpec:
    experiment_id: str
    target_strategy_id: str
    base: MultiMarketBacktestSpec
    parameter_space: tuple[ExperimentParameterSpace, ...] = ()
    schema_version: int = 1
    strategy_kinds: tuple[str, ...] = ()
    callback_parameter_space: tuple[CallbackParameterSpace, ...] = ()
    split_plan: ExperimentSplitPlan | None = None
    search: ExperimentSearchPlan | None = None

    def to_dict(self) -> dict[str, Any]:
        value = {
            "schema_version": self.schema_version,
            "experiment_id": self.experiment_id,
            "target_strategy_id": self.target_strategy_id,
            "base": self.base.to_dict(),
            "parameter_space": [dimension.to_dict() for dimension in self.parameter_space],
        }
        if self.strategy_kinds:
            value["strategy_kinds"] = sorted(self.strategy_kinds)
        if self.callback_parameter_space:
            value["callback_parameter_space"] = [
                dimension.to_dict() for dimension in self.callback_parameter_space
            ]
        if self.split_plan is not None:
            value["split_plan"] = self.split_plan.to_dict()
        if self.search is not None:
            value["search"] = self.search.to_dict()
        return value


@dataclass(frozen=True)
class RunMultiMarketDepthExperimentSpec:
    experiment_id: str
    target_strategy_id: str
    base: MultiMarketDepthBacktestSpec
    parameter_space: tuple[ExperimentParameterSpace, ...] = ()
    schema_version: int = 1
    strategy_kinds: tuple[str, ...] = ()
    callback_parameter_space: tuple[CallbackParameterSpace, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        value = {
            "schema_version": self.schema_version,
            "experiment_id": self.experiment_id,
            "target_strategy_id": self.target_strategy_id,
            "base": self.base.to_dict(),
            "parameter_space": [dimension.to_dict() for dimension in self.parameter_space],
        }
        if self.strategy_kinds:
            value["strategy_kinds"] = sorted(self.strategy_kinds)
        if self.callback_parameter_space:
            value["callback_parameter_space"] = [
                dimension.to_dict() for dimension in self.callback_parameter_space
            ]
        return value


@dataclass(frozen=True)
class RiskParityAssetSpec:
    instrument: str
    mark_price_raw: int
    returns_bps: tuple[int, ...]

    def to_dict(self) -> dict[str, Any]:
        return {"instrument": self.instrument, "mark_price_raw": self.mark_price_raw,
                "returns_bps": list(self.returns_bps)}


@dataclass(frozen=True)
class RiskParitySpec:
    portfolio_id: str
    available_cash_raw: int
    target_gross_notional_raw: int
    assets: tuple[RiskParityAssetSpec, ...]
    current_positions: dict[str, int] = field(default_factory=dict)
    max_turnover_bps: int = 10_000
    min_trade_notional_raw: int = 0
    schema_version: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {"schema_version": self.schema_version, "portfolio_id": self.portfolio_id,
                "available_cash_raw": self.available_cash_raw,
                "target_gross_notional_raw": self.target_gross_notional_raw,
                "current_positions": self.current_positions,
                "assets": [asset.to_dict() for asset in self.assets],
                "max_turnover_bps": self.max_turnover_bps,
                "min_trade_notional_raw": self.min_trade_notional_raw}


@dataclass(frozen=True)
class RiskParityResult:
    schema_version: int
    portfolio_id: str
    plan_hash: str
    plan: dict[str, Any]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RiskParityResult":
        return cls(value["schema_version"], value["portfolio_id"], value["plan_hash"], value["plan"])


@dataclass(frozen=True)
class RunDepthExperimentSpec:
    experiment_id: str
    base: DepthBacktestSpec
    parameter_space: tuple[ExperimentParameterSpace, ...]
    schema_version: int = 1
    strategy_kinds: tuple[str, ...] = ()
    split_plan: ExperimentSplitPlan | None = None

    def to_dict(self) -> dict[str, Any]:
        value = {
            "schema_version": self.schema_version,
            "experiment_id": self.experiment_id,
            "base": self.base.to_dict(),
            "parameter_space": [dimension.to_dict() for dimension in self.parameter_space],
        }
        if self.strategy_kinds:
            value["strategy_kinds"] = sorted(self.strategy_kinds)
        if self.split_plan is not None:
            value["split_plan"] = self.split_plan.to_dict()
        return value


@dataclass(frozen=True)
class ExperimentCandidatePruning:
    processed_bars: int
    observed_max_drawdown_bps: int
    max_training_drawdown_bps: int

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentCandidatePruning":
        return cls(
            processed_bars=value["processed_bars"],
            observed_max_drawdown_bps=value["observed_max_drawdown_bps"],
            max_training_drawdown_bps=value["max_training_drawdown_bps"],
        )


@dataclass(frozen=True)
class ExperimentCandidateResult:
    ordinal: int
    parameters: dict[str, int]
    outcome: BacktestOutcome | None
    error: str | None
    strategy_kind: str | None = None
    pruning: ExperimentCandidatePruning | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentCandidateResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters=value["parameters"],
            outcome=BacktestOutcome.from_dict(raw_outcome) if raw_outcome is not None else None,
            error=value.get("error"),
            strategy_kind=value.get("strategy_kind"),
            pruning=(
                ExperimentCandidatePruning.from_dict(value["pruning"])
                if value.get("pruning") is not None
                else None
            ),
        )


@dataclass(frozen=True)
class ExperimentFoldSearchReport:
    fold: int
    seed: int
    train_range: tuple[int, int]
    test_range: tuple[int, int]
    trials: tuple[ExperimentSearchTrial, ...]
    candidates: tuple[ExperimentCandidateResult, ...]
    selected_ordinal: int | None
    selected_run_manifest: str | None
    neighborhood: ExperimentNeighborhoodReport | None = None
    cost_sensitivity: tuple["ExecutionCostSensitivityResult", ...] = ()

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentFoldSearchReport":
        return cls(
            fold=value["fold"],
            seed=value["seed"],
            train_range=tuple(value["train_range"]),
            test_range=tuple(value["test_range"]),
            trials=tuple(ExperimentSearchTrial.from_dict(item) for item in value["trials"]),
            candidates=tuple(ExperimentCandidateResult.from_dict(item) for item in value["candidates"]),
            selected_ordinal=value.get("selected_ordinal"),
            selected_run_manifest=value.get("selected_run_manifest"),
            neighborhood=(
                ExperimentNeighborhoodReport.from_dict(value["neighborhood"])
                if value.get("neighborhood") is not None
                else None
            ),
            cost_sensitivity=tuple(
                ExecutionCostSensitivityResult.from_dict(item)
                for item in value.get("cost_sensitivity", ())
            ),
        )


@dataclass(frozen=True)
class ExecutionCostSensitivityFoldDelta:
    fold: int
    train_range: tuple[int, int]
    test_range: tuple[int, int]
    training_return_delta_bps: int
    training_drawdown_delta_bps: int
    out_of_sample_return_delta_bps: int
    out_of_sample_drawdown_delta_bps: int

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExecutionCostSensitivityFoldDelta":
        return cls(
            fold=value["fold"],
            train_range=tuple(value["train_range"]),
            test_range=tuple(value["test_range"]),
            training_return_delta_bps=value["training_return_delta_bps"],
            training_drawdown_delta_bps=value["training_drawdown_delta_bps"],
            out_of_sample_return_delta_bps=value["out_of_sample_return_delta_bps"],
            out_of_sample_drawdown_delta_bps=value["out_of_sample_drawdown_delta_bps"],
        )


@dataclass(frozen=True)
class ExecutionCostSensitivityNeighborResult:
    ordinal: int
    parameters: dict[str, int]
    fold_deltas: tuple[ExecutionCostSensitivityFoldDelta, ...]
    cost_robustness_passed: bool
    outcome: BacktestOutcome | None
    error: str | None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExecutionCostSensitivityNeighborResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters={key: int(item) for key, item in value["parameters"].items()},
            fold_deltas=tuple(
                ExecutionCostSensitivityFoldDelta.from_dict(item)
                for item in value.get("fold_deltas", ())
            ),
            cost_robustness_passed=value["cost_robustness_passed"],
            outcome=BacktestOutcome.from_dict(raw_outcome) if raw_outcome is not None else None,
            error=value.get("error"),
        )


@dataclass(frozen=True)
class ExecutionCostSensitivityNeighborhoodResult:
    radius: int
    possible_neighbors: int
    evaluated_neighbors: int
    successful_neighbors: int
    passed_neighbors: int
    complete: bool
    passed: bool
    candidates: tuple[ExecutionCostSensitivityNeighborResult, ...]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExecutionCostSensitivityNeighborhoodResult":
        return cls(
            radius=value["radius"],
            possible_neighbors=value["possible_neighbors"],
            evaluated_neighbors=value["evaluated_neighbors"],
            successful_neighbors=value["successful_neighbors"],
            passed_neighbors=value["passed_neighbors"],
            complete=value["complete"],
            passed=value["passed"],
            candidates=tuple(
                ExecutionCostSensitivityNeighborResult.from_dict(item)
                for item in value.get("candidates", ())
            ),
        )


@dataclass(frozen=True)
class ExecutionCostSensitivityResult:
    selected_ordinal: int
    name: str
    fill_model: str
    return_delta_bps: int | None
    drawdown_delta_bps: int | None
    outcome: BacktestOutcome | None
    error: str | None
    execution_cost_rules: dict[str, Any] | None = None
    ashare_rules: dict[str, Any] | None = None
    fold_deltas: tuple[ExecutionCostSensitivityFoldDelta, ...] = ()
    max_training_return_degradation_bps: int | None = None
    cost_robustness_passed: bool | None = None
    max_neighborhood_training_return_degradation_bps: int | None = None
    neighborhood_cost_robustness: ExecutionCostSensitivityNeighborhoodResult | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExecutionCostSensitivityResult":
        raw_outcome = value.get("outcome")
        return cls(
            selected_ordinal=value["selected_ordinal"],
            name=value["name"],
            fill_model=value["fill_model"],
            return_delta_bps=value.get("return_delta_bps"),
            drawdown_delta_bps=value.get("drawdown_delta_bps"),
            outcome=BacktestOutcome.from_dict(raw_outcome) if raw_outcome is not None else None,
            error=value.get("error"),
            execution_cost_rules=value.get("execution_cost_rules"),
            ashare_rules=value.get("ashare_rules"),
            fold_deltas=tuple(
                ExecutionCostSensitivityFoldDelta.from_dict(item)
                for item in value.get("fold_deltas", ())
            ),
            max_training_return_degradation_bps=value.get("max_training_return_degradation_bps"),
            cost_robustness_passed=value.get("cost_robustness_passed"),
            max_neighborhood_training_return_degradation_bps=value.get(
                "max_neighborhood_training_return_degradation_bps"
            ),
            neighborhood_cost_robustness=(
                ExecutionCostSensitivityNeighborhoodResult.from_dict(
                    value["neighborhood_cost_robustness"]
                )
                if value.get("neighborhood_cost_robustness") is not None
                else None
            ),
        )


@dataclass(frozen=True)
class ExperimentFoldReport:
    fold: int
    train_range: tuple[int, int]
    test_range: tuple[int, int]
    selected_ordinal: int
    selected_parameters: dict[str, int]
    in_sample_return_bps: int
    out_of_sample_return_bps: int
    selected_training_robustness_score_bps: int | None = None
    selected_training_max_drawdown_bps: int | None = None
    max_training_drawdown_bps: int | None = None
    selected_strategy_kind: str | None = None
    purge_range: tuple[int, int] | None = None
    embargo_range: tuple[int, int] | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentFoldReport":
        return cls(
            fold=value["fold"],
            train_range=tuple(value["train_range"]),
            test_range=tuple(value["test_range"]),
            selected_ordinal=value["selected_ordinal"],
            selected_parameters=value["selected_parameters"],
            in_sample_return_bps=value["in_sample_return_bps"],
            out_of_sample_return_bps=value["out_of_sample_return_bps"],
            selected_training_robustness_score_bps=value.get("selected_training_robustness_score_bps"),
            selected_training_max_drawdown_bps=value.get("selected_training_max_drawdown_bps"),
            max_training_drawdown_bps=value.get("max_training_drawdown_bps"),
            selected_strategy_kind=value.get("selected_strategy_kind"),
            purge_range=tuple(value["purge_range"]) if value.get("purge_range") else None,
            embargo_range=tuple(value["embargo_range"]) if value.get("embargo_range") else None,
        )


@dataclass(frozen=True)
class ExperimentCrossFoldRobustness:
    folds_evaluated: int
    positive_training_folds: int
    minimum_training_return_bps: int
    worst_training_drawdown_bps: int
    positive_out_of_sample_folds: int
    minimum_out_of_sample_return_bps: int

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentCrossFoldRobustness":
        return cls(**value)


@dataclass(frozen=True)
class ExperimentOutOfSampleReport:
    folds: tuple[ExperimentFoldReport, ...]
    in_sample_return_bps: int
    out_of_sample_return_bps: int
    degradation_bps: int
    cross_fold_robustness: ExperimentCrossFoldRobustness | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentOutOfSampleReport":
        return cls(
            folds=tuple(ExperimentFoldReport.from_dict(item) for item in value["folds"]),
            in_sample_return_bps=value["in_sample_return_bps"],
            out_of_sample_return_bps=value["out_of_sample_return_bps"],
            degradation_bps=value["degradation_bps"],
            cross_fold_robustness=(
                ExperimentCrossFoldRobustness.from_dict(value["cross_fold_robustness"])
                if value.get("cross_fold_robustness") is not None
                else None
            ),
        )


@dataclass(frozen=True)
class ExperimentBaselineReport:
    name: str
    return_bps: int
    max_drawdown_bps: int

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "ExperimentBaselineReport":
        return cls(
            name=value["name"],
            return_bps=value["return_bps"],
            max_drawdown_bps=value["max_drawdown_bps"],
        )


@dataclass(frozen=True)
class RunExperimentResult:
    schema_version: int
    experiment_id: str
    total_candidates: int
    completed_candidates: int
    succeeded_candidates: int
    failed_candidates: int
    spec_fingerprint: str
    candidates: tuple[ExperimentCandidateResult, ...]
    comparison: CompareRunsResult | None
    artifact_path: str
    canonical_run_spec_json: str | None = None
    canonical_run_spec_fingerprint: str | None = None
    input_data_fingerprint: str | None = None
    result_hash: str | None = None
    run_manifest: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None
    pruned_candidates: int = 0
    out_of_sample: ExperimentOutOfSampleReport | None = None
    baselines: tuple[ExperimentBaselineReport, ...] = ()
    search: ExperimentSearchReport | None = None
    cost_sensitivity: tuple[ExecutionCostSensitivityResult, ...] = ()

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RunExperimentResult":
        comparison = value.get("comparison")
        return cls(
            schema_version=value["schema_version"],
            experiment_id=value["experiment_id"],
            total_candidates=value["total_candidates"],
            completed_candidates=value["completed_candidates"],
            succeeded_candidates=value["succeeded_candidates"],
            failed_candidates=value["failed_candidates"],
            spec_fingerprint=value["spec_fingerprint"],
            canonical_run_spec_json=value.get("canonical_run_spec_json"),
            canonical_run_spec_fingerprint=value.get("canonical_run_spec_fingerprint"),
            input_data_fingerprint=value.get("input_data_fingerprint"),
            result_hash=value.get("result_hash"),
            run_manifest=value.get("run_manifest"),
            run_record=value.get("run_record"),
            artifact_locations=value.get("artifact_locations"),
            pruned_candidates=value.get("pruned_candidates", 0),
            candidates=tuple(
                ExperimentCandidateResult.from_dict(item) for item in value["candidates"]
            ),
            comparison=CompareRunsResult.from_dict(comparison) if comparison is not None else None,
            artifact_path=value["artifact_path"],
            out_of_sample=(
                ExperimentOutOfSampleReport.from_dict(value["out_of_sample"])
                if value.get("out_of_sample") is not None
                else None
            ),
            baselines=tuple(
                ExperimentBaselineReport.from_dict(item) for item in value.get("baselines", ())
            ),
            search=(
                ExperimentSearchReport.from_dict(value["search"])
                if value.get("search") is not None
                else None
            ),
            cost_sensitivity=tuple(
                ExecutionCostSensitivityResult.from_dict(item)
                for item in value.get("cost_sensitivity", ())
            ),
        )


@dataclass(frozen=True)
class OrderPolicy:
    reduce_only: bool = False
    position_side: Literal["net", "long", "short"] = "net"
    margin_mode: Literal["cash", "cross", "isolated"] = "cash"
    position_mode: Literal["one_way", "hedge"] = "one_way"
    leverage: int = 1
    post_only: bool = False

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class QueuePositionDisabled:
    """Preserve the Rust tagged queue model's explicit disabled variant."""

    kind: Literal["disabled"] = "disabled"

    def to_dict(self) -> dict[str, str]:
        return {"kind": self.kind}


@dataclass(frozen=True)
class QueuePositionFifoVolumeEstimate:
    """Queue advancement estimated from displayed depth reduction."""

    volume_advance_bps: int
    kind: Literal["fifo_volume_estimate"] = "fifo_volume_estimate"

    def to_dict(self) -> dict[str, Any]:
        return {"kind": self.kind, "volume_advance_bps": self.volume_advance_bps}


@dataclass(frozen=True)
class MarketMakingSpec:
    spread_bps: int
    quote_qty_raw: int
    max_inventory_raw: int
    tick_size_raw: int
    inventory_skew_bps: int = 0

    def to_dict(self) -> dict[str, int]:
        return asdict(self)


@dataclass(frozen=True)
class DepthBacktestSpec:
    run_id: str
    depth_path: str
    tier: Literal["l1", "l2"]
    settlement_currency: str
    initial_cash_raw: int
    output_dir: str
    strategy: BuiltinStrategySpec
    fee_bps: int | None = None
    latency_snapshots: int = 0
    queue_position_bps: int = 0
    market_impact_bps: int = 0
    schema_version: int = 1
    market_spec: TradingInstrumentSpec | dict[str, Any] | None = None
    order_policy: OrderPolicy | dict[str, Any] | None = None
    market_making: MarketMakingSpec | dict[str, int] | None = None
    account_id: str | None = None
    portfolio: PortfolioBacktestConfig | dict[str, Any] | None = None
    manifest_run_id: str | None = None
    queue_position_model: QueuePositionDisabled | QueuePositionFifoVolumeEstimate | dict[str, Any] | None = None
    execution_cost_rules: BacktestExecutionCostRules | dict[str, Any] | None = None
    execution_cost_source: str | None = None
    risk_rules: BacktestRiskRules | dict[str, Any] | None = None
    allow_short: bool | None = None
    declared_ashare_rules: str | None = None
    declared_fill_model: str | None = None
    declared_bar_volume_participation_bps: int | None = None
    quality_manifest_path: str | None = None
    runtime_config_path: str | None = None
    market_spec_path: str | None = None
    market_spec_source: str | None = None
    account_base_source: str | None = None
    signal_source: str | None = None
    signal_declared_unused: str | None = None
    funding_bps: int = 0
    funding_events: tuple[FundingRateEvent | dict[str, Any], ...] = ()

    def to_dict(self) -> dict[str, Any]:
        payload = {**asdict(self), "strategy": self.strategy.to_dict()}
        if self.funding_bps == 0:
            payload.pop("funding_bps", None)
        if self.funding_events:
            payload["funding_events"] = [
                event.to_dict() if hasattr(event, "to_dict") else dict(event)
                for event in self.funding_events
            ]
        else:
            payload.pop("funding_events", None)
        if isinstance(self.market_making, MarketMakingSpec):
            payload["market_making"] = self.market_making.to_dict()
        if isinstance(self.portfolio, PortfolioBacktestConfig):
            payload["portfolio"] = self.portfolio.to_dict()
        for key in ("queue_position_model", "execution_cost_rules", "risk_rules"):
            nested = getattr(self, key)
            if nested is not None and hasattr(nested, "to_dict"):
                payload[key] = nested.to_dict()
        # Mirror Rust's skip_serializing_if on these optional v1 extensions so
        # legacy requests keep their historical JSON shape across SDKs.
        for optional_field in (
            "market_spec",
            "order_policy",
            "market_making",
            "account_id",
            "portfolio",
            "manifest_run_id",
            "fee_bps",
            "queue_position_model",
            "execution_cost_rules",
            "execution_cost_source",
            "risk_rules",
            "allow_short",
            "declared_ashare_rules",
            "declared_fill_model",
            "declared_bar_volume_participation_bps",
            "quality_manifest_path",
            "runtime_config_path",
            "market_spec_path",
            "market_spec_source",
            "account_base_source",
            "signal_source",
            "signal_declared_unused",
        ):
            if payload[optional_field] is None:
                del payload[optional_field]
        return payload


@dataclass(frozen=True)
class DepthBacktestOutcome:
    run_id: str
    instrument: str
    tier: str
    result_hash: str
    data_fingerprint: str
    fills: int
    equity_points: int
    return_bps: int
    max_drawdown_bps: int
    artifacts: dict[str, str]
    account_id: str | None = None
    snapshots: int = 0
    manifest_digest: str = ""
    manifest_run_id: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "DepthBacktestOutcome":
        return cls(**value)


@dataclass(frozen=True)
class DepthExperimentCandidateResult:
    ordinal: int
    parameters: dict[str, int]
    outcome: DepthBacktestOutcome | None
    error: str | None
    strategy_kind: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "DepthExperimentCandidateResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters=value["parameters"],
            outcome=DepthBacktestOutcome.from_dict(raw_outcome) if raw_outcome else None,
            error=value.get("error"),
            strategy_kind=value.get("strategy_kind"),
        )


@dataclass(frozen=True)
class DepthExperimentRankedCandidate:
    rank: int
    ordinal: int
    run_id: str
    return_bps: int
    max_drawdown_bps: int
    result_hash: str


@dataclass(frozen=True)
class RunDepthExperimentResult:
    schema_version: int
    experiment_id: str
    spec_fingerprint: str
    total_candidates: int
    completed_candidates: int
    succeeded_candidates: int
    failed_candidates: int
    candidates: tuple[DepthExperimentCandidateResult, ...]
    ranking: tuple[DepthExperimentRankedCandidate, ...]
    artifact_path: str
    canonical_run_spec_json: str | None = None
    canonical_run_spec_fingerprint: str | None = None
    input_data_fingerprint: str | None = None
    result_hash: str | None = None
    run_manifest: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None
    ranking_basis: str | None = None
    out_of_sample: ExperimentOutOfSampleReport | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RunDepthExperimentResult":
        return cls(
            schema_version=value["schema_version"],
            experiment_id=value["experiment_id"],
            spec_fingerprint=value["spec_fingerprint"],
            total_candidates=value["total_candidates"],
            completed_candidates=value["completed_candidates"],
            succeeded_candidates=value["succeeded_candidates"],
            failed_candidates=value["failed_candidates"],
            candidates=tuple(DepthExperimentCandidateResult.from_dict(item) for item in value["candidates"]),
            ranking=tuple(DepthExperimentRankedCandidate(**item) for item in value["ranking"]),
            artifact_path=value["artifact_path"],
            canonical_run_spec_json=value.get("canonical_run_spec_json"),
            canonical_run_spec_fingerprint=value.get("canonical_run_spec_fingerprint"),
            input_data_fingerprint=value.get("input_data_fingerprint"),
            result_hash=value.get("result_hash"),
            run_manifest=value.get("run_manifest"),
            run_record=value.get("run_record"),
            artifact_locations=value.get("artifact_locations"),
            ranking_basis=value.get("ranking_basis"),
            out_of_sample=(
                ExperimentOutOfSampleReport.from_dict(value["out_of_sample"])
                if value.get("out_of_sample") is not None
                else None
            ),
        )


@dataclass(frozen=True)
class InstrumentId:
    symbol: str
    venue: str

    def to_dict(self) -> dict[str, str]:
        return asdict(self)


@dataclass(frozen=True)
class TradingInstrumentSpec:
    """The normalized Rust product contract consumed by market-aware app runs."""

    instrument: InstrumentId | dict[str, str]
    product: Literal["spot", "margin", "perpetual", "future", "option"]
    base_currency: str
    quote_currency: str
    settlement_currency: str
    contract_size: int
    linear: bool
    inverse: bool
    price_tick: int
    qty_step: int
    min_qty: int
    max_leverage: int
    maintenance_margin_bps: int
    valid_from: int
    valid_to: int | None = None

    def to_dict(self) -> dict[str, Any]:
        value = asdict(self)
        if isinstance(self.instrument, InstrumentId):
            value["instrument"] = self.instrument.to_dict()
        return value


@dataclass(frozen=True)
class FundingRateEvent:
    """Historical derivative funding rate at an exchange-declared settlement time."""

    instrument: InstrumentId | dict[str, str]
    settlement_ts: int
    rate_bps: int
    funding_interval_ms: int | None = None

    def to_dict(self) -> dict[str, Any]:
        value = asdict(self)
        if isinstance(self.instrument, InstrumentId):
            value["instrument"] = self.instrument.to_dict()
        if self.funding_interval_ms is None:
            value.pop("funding_interval_ms", None)
        elif (
            isinstance(self.funding_interval_ms, bool)
            or not isinstance(self.funding_interval_ms, int)
            or not 60_000 <= self.funding_interval_ms <= 86_400_000
        ):
            raise ValueError("funding_interval_ms must be between 60000 and 86400000")
        return value


@dataclass(frozen=True)
class MultiLegBacktestSpec:
    run_id: str
    primary_bars_path: str
    reference_bars_path: str
    settlement_currency: str
    primary_initial_cash_raw: int
    reference_initial_cash_raw: int
    output_dir: str
    strategy: BuiltinStrategySpec
    primary_initial_cash_exact: dict[str, Any] | None = None
    reference_initial_cash_exact: dict[str, Any] | None = None
    seed: int = 0
    primary_market_spec: TradingInstrumentSpec | dict[str, Any] | None = None
    reference_market_spec: TradingInstrumentSpec | dict[str, Any] | None = None
    maker_fee_bps: int = 2
    taker_fee_bps: int = 5
    primary_maker_fee_bps: int | None = None
    primary_taker_fee_bps: int | None = None
    reference_maker_fee_bps: int | None = None
    reference_taker_fee_bps: int | None = None
    funding_bps: int = 0
    funding_events: tuple[FundingRateEvent | dict[str, Any], ...] = ()
    fill_model: Literal["next_bar_open", "best_price", "one_tick_slippage"] = "next_bar_open"
    schema_version: int = 1
    account_id: str | None = None
    primary_dataset_manifest_path: str | None = None
    reference_dataset_manifest_path: str | None = None

    def with_initial_cash_exact(
        self, primary: str | int | Decimal, reference: str | int | Decimal
    ) -> "MultiLegBacktestSpec":
        """Return a v2 spec with exact leg principals and toward-zero raw projections."""
        primary_wire, primary_raw = _multi_leg_exact_cash(primary)
        reference_wire, reference_raw = _multi_leg_exact_cash(reference)
        if primary_raw < 0 or reference_raw < 0:
            raise ValueError("exact multi-leg principal raw projection must be non-negative")
        _validate_multi_leg_exact_cash_total(primary_wire, reference_wire)
        return replace(
            self,
            schema_version=2,
            primary_initial_cash_raw=primary_raw,
            reference_initial_cash_raw=reference_raw,
            primary_initial_cash_exact=primary_wire,
            reference_initial_cash_exact=reference_wire,
        )

    def to_dict(self) -> dict[str, Any]:
        payload = {**asdict(self), "strategy": self.strategy.to_dict()}
        if self.primary_initial_cash_exact is None:
            payload.pop("primary_initial_cash_exact")
        if self.reference_initial_cash_exact is None:
            payload.pop("reference_initial_cash_exact")
        if self.funding_events:
            payload["funding_events"] = [
                event.to_dict() if isinstance(event, FundingRateEvent) else dict(event)
                for event in self.funding_events
            ]
        else:
            payload.pop("funding_events", None)
        if self.account_id is None:
            payload.pop("account_id")
        if self.primary_dataset_manifest_path is None:
            payload.pop("primary_dataset_manifest_path")
        if self.reference_dataset_manifest_path is None:
            payload.pop("reference_dataset_manifest_path")
        return payload


def _multi_leg_exact_cash(value: str | int | Decimal) -> tuple[dict[str, Any], int]:
    try:
        decimal = value if isinstance(value, Decimal) else Decimal(str(value))
    except (InvalidOperation, ValueError) as error:
        raise ValueError("exact multi-leg principal must be a decimal value") from error
    if not decimal.is_finite() or decimal <= 0:
        raise ValueError("exact multi-leg principal must be finite and positive")
    sign, digits, exponent = decimal.as_tuple()
    coefficient = int("".join(str(digit) for digit in digits) or "0")
    if sign:
        coefficient = -coefficient
    scale = max(-exponent, 0)
    if exponent > 0:
        coefficient *= 10**exponent
    while scale and coefficient % 10 == 0:
        coefficient //= 10
        scale -= 1
    if scale > 18 or coefficient <= 0 or coefficient > (1 << 127) - 1:
        raise ValueError("exact multi-leg principal is outside supported decimal range")
    raw = coefficient * 10 ** (9 - scale) if scale <= 9 else coefficient // 10 ** (scale - 9)
    if raw > (1 << 127) - 1:
        raise ValueError("exact multi-leg principal raw projection is outside i128 range")
    return {"coefficient": str(coefficient), "scale": scale}, raw


def _validate_multi_leg_exact_cash_total(
    primary: Mapping[str, Any], reference: Mapping[str, Any]
) -> None:
    scale = max(int(primary["scale"]), int(reference["scale"]))
    total = int(primary["coefficient"]) * 10 ** (scale - int(primary["scale"]))
    total += int(reference["coefficient"]) * 10 ** (scale - int(reference["scale"]))
    while scale and total % 10 == 0:
        total //= 10
        scale -= 1
    if scale > 18 or total <= 0 or total > (1 << 127) - 1:
        raise ValueError("combined exact multi-leg principal is outside supported decimal range")
    raw = total * 10 ** (9 - scale) if scale <= 9 else total // 10 ** (scale - 9)
    if raw > (1 << 127) - 1:
        raise ValueError("combined exact multi-leg principal raw projection is outside i128 range")


@dataclass(frozen=True)
class MultiLegBacktestOutcome:
    run_id: str
    primary_instrument: str
    reference_instrument: str
    primary_result_hash: str
    reference_result_hash: str
    combined_return_bps: int
    primary_fills: int
    reference_fills: int
    attribution_artifact: str
    account_id: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiLegBacktestOutcome":
        return cls(**value)


@dataclass(frozen=True)
class MultiLegExperimentCandidateResult:
    ordinal: int
    parameters: dict[str, int]
    outcome: MultiLegBacktestOutcome | None
    error: str | None
    strategy_kind: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiLegExperimentCandidateResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters=value["parameters"],
            outcome=MultiLegBacktestOutcome.from_dict(raw_outcome) if raw_outcome else None,
            error=value.get("error"),
            strategy_kind=value.get("strategy_kind"),
        )


@dataclass(frozen=True)
class MultiLegExperimentRankedCandidate:
    rank: int
    ordinal: int
    run_id: str
    combined_return_bps: int
    primary_result_hash: str
    reference_result_hash: str


@dataclass(frozen=True)
class RunMultiLegExperimentResult:
    schema_version: int
    experiment_id: str
    spec_fingerprint: str
    total_candidates: int
    completed_candidates: int
    succeeded_candidates: int
    failed_candidates: int
    candidates: tuple[MultiLegExperimentCandidateResult, ...]
    ranking: tuple[MultiLegExperimentRankedCandidate, ...]
    artifact_path: str
    canonical_run_spec_json: str | None = None
    canonical_run_spec_fingerprint: str | None = None
    input_data_fingerprint: str | None = None
    result_hash: str | None = None
    run_manifest: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RunMultiLegExperimentResult":
        return cls(
            schema_version=value["schema_version"],
            experiment_id=value["experiment_id"],
            spec_fingerprint=value["spec_fingerprint"],
            total_candidates=value["total_candidates"],
            completed_candidates=value["completed_candidates"],
            succeeded_candidates=value["succeeded_candidates"],
            failed_candidates=value["failed_candidates"],
            candidates=tuple(
                MultiLegExperimentCandidateResult.from_dict(item)
                for item in value["candidates"]
            ),
            ranking=tuple(MultiLegExperimentRankedCandidate(**item) for item in value["ranking"]),
            artifact_path=value["artifact_path"],
            canonical_run_spec_json=value.get("canonical_run_spec_json"),
            canonical_run_spec_fingerprint=value.get("canonical_run_spec_fingerprint"),
            input_data_fingerprint=value.get("input_data_fingerprint"),
            result_hash=value.get("result_hash"),
            run_manifest=value.get("run_manifest"),
            run_record=value.get("run_record"),
            artifact_locations=value.get("artifact_locations"),
        )


@dataclass(frozen=True)
class MultiMarketExperimentCandidateResult:
    ordinal: int
    parameters: dict[str, int]
    outcome: MultiMarketBacktestOutcome | None
    error: str | None
    strategy_kind: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketExperimentCandidateResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters=value["parameters"],
            outcome=MultiMarketBacktestOutcome.from_dict(raw_outcome) if raw_outcome else None,
            error=value.get("error"),
            strategy_kind=value.get("strategy_kind"),
        )


@dataclass(frozen=True)
class MultiMarketExperimentRankedCandidate:
    rank: int
    ordinal: int
    run_id: str
    return_bps: int
    max_drawdown_bps: int
    shared_result_hash: str


@dataclass(frozen=True)
class MultiMarketExperimentFoldCandidateFailure:
    fold: int
    ordinal: int
    error: str


@dataclass(frozen=True)
class MultiMarketExperimentFoldSearchReport:
    fold: int
    seed: int
    train_range: tuple[int, int]
    test_range: tuple[int, int]
    trials: tuple[ExperimentSearchTrial, ...]

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketExperimentFoldSearchReport":
        return cls(
            fold=value["fold"],
            seed=value["seed"],
            train_range=tuple(value["train_range"]),
            test_range=tuple(value["test_range"]),
            trials=tuple(ExperimentSearchTrial.from_dict(item) for item in value["trials"]),
        )


@dataclass(frozen=True)
class MultiMarketExperimentSearchReport:
    algorithm: Literal["random", "tpe", "tpe_kde", "pareto_tpe"]
    objective: Literal["return", "pareto_return_drawdown"]
    seed: int
    budget: int
    fold_local_search: bool
    fold_searches: tuple[MultiMarketExperimentFoldSearchReport, ...]
    max_training_drawdown_bps: int | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketExperimentSearchReport":
        return cls(
            algorithm=value["algorithm"],
            objective=value["objective"],
            seed=value["seed"],
            budget=value["budget"],
            max_training_drawdown_bps=value.get("max_training_drawdown_bps"),
            fold_local_search=value["fold_local_search"],
            fold_searches=tuple(
                MultiMarketExperimentFoldSearchReport.from_dict(item)
                for item in value["fold_searches"]
            ),
        )


@dataclass(frozen=True)
class RunMultiMarketExperimentResult:
    schema_version: int
    experiment_id: str
    target_strategy_id: str
    spec_fingerprint: str
    total_candidates: int
    completed_candidates: int
    succeeded_candidates: int
    failed_candidates: int
    candidates: tuple[MultiMarketExperimentCandidateResult, ...]
    ranking: tuple[MultiMarketExperimentRankedCandidate, ...]
    artifact_path: str
    out_of_sample: ExperimentOutOfSampleReport | None = None
    fold_candidate_failures: tuple[MultiMarketExperimentFoldCandidateFailure, ...] = ()
    search: MultiMarketExperimentSearchReport | None = None
    canonical_run_spec_json: str | None = None
    canonical_run_spec_fingerprint: str | None = None
    input_data_fingerprint: str | None = None
    result_hash: str | None = None
    run_manifest: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RunMultiMarketExperimentResult":
        return cls(
            schema_version=value["schema_version"],
            experiment_id=value["experiment_id"],
            target_strategy_id=value["target_strategy_id"],
            spec_fingerprint=value["spec_fingerprint"],
            total_candidates=value["total_candidates"],
            completed_candidates=value["completed_candidates"],
            succeeded_candidates=value["succeeded_candidates"],
            failed_candidates=value["failed_candidates"],
            candidates=tuple(MultiMarketExperimentCandidateResult.from_dict(item) for item in value["candidates"]),
            ranking=tuple(MultiMarketExperimentRankedCandidate(**item) for item in value["ranking"]),
            out_of_sample=(
                ExperimentOutOfSampleReport.from_dict(value["out_of_sample"])
                if value.get("out_of_sample") is not None
                else None
            ),
            fold_candidate_failures=tuple(
                MultiMarketExperimentFoldCandidateFailure(**item)
                for item in value.get("fold_candidate_failures", ())
            ),
            search=(
                MultiMarketExperimentSearchReport.from_dict(value["search"])
                if value.get("search") is not None
                else None
            ),
            artifact_path=value["artifact_path"],
            canonical_run_spec_json=value.get("canonical_run_spec_json"),
            canonical_run_spec_fingerprint=value.get("canonical_run_spec_fingerprint"),
            input_data_fingerprint=value.get("input_data_fingerprint"),
            result_hash=value.get("result_hash"),
            run_manifest=value.get("run_manifest"),
            run_record=value.get("run_record"),
            artifact_locations=value.get("artifact_locations"),
        )


@dataclass(frozen=True)
class MultiMarketDepthExperimentCandidateResult:
    ordinal: int
    parameters: dict[str, int]
    outcome: MultiMarketDepthBacktestOutcome | None
    error: str | None
    strategy_kind: str | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketDepthExperimentCandidateResult":
        raw_outcome = value.get("outcome")
        return cls(
            ordinal=value["ordinal"],
            parameters=value["parameters"],
            outcome=MultiMarketDepthBacktestOutcome.from_dict(raw_outcome) if raw_outcome else None,
            error=value.get("error"),
            strategy_kind=value.get("strategy_kind"),
        )


@dataclass(frozen=True)
class MultiMarketDepthExperimentRankedCandidate:
    rank: int
    ordinal: int
    run_id: str
    return_bps: int
    max_drawdown_bps: int
    shared_result_hash: str


@dataclass(frozen=True)
class RunMultiMarketDepthExperimentResult:
    schema_version: int
    experiment_id: str
    target_strategy_id: str
    spec_fingerprint: str
    total_candidates: int
    completed_candidates: int
    succeeded_candidates: int
    failed_candidates: int
    candidates: tuple[MultiMarketDepthExperimentCandidateResult, ...]
    ranking: tuple[MultiMarketDepthExperimentRankedCandidate, ...]
    artifact_path: str
    canonical_run_spec_json: str | None = None
    canonical_run_spec_fingerprint: str | None = None
    input_data_fingerprint: str | None = None
    result_hash: str | None = None
    run_manifest: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "RunMultiMarketDepthExperimentResult":
        return cls(
            schema_version=value["schema_version"],
            experiment_id=value["experiment_id"],
            target_strategy_id=value["target_strategy_id"],
            spec_fingerprint=value["spec_fingerprint"],
            total_candidates=value["total_candidates"],
            completed_candidates=value["completed_candidates"],
            succeeded_candidates=value["succeeded_candidates"],
            failed_candidates=value["failed_candidates"],
            candidates=tuple(MultiMarketDepthExperimentCandidateResult.from_dict(item) for item in value["candidates"]),
            ranking=tuple(MultiMarketDepthExperimentRankedCandidate(**item) for item in value["ranking"]),
            artifact_path=value["artifact_path"],
            canonical_run_spec_json=value.get("canonical_run_spec_json"),
            canonical_run_spec_fingerprint=value.get("canonical_run_spec_fingerprint"),
            input_data_fingerprint=value.get("input_data_fingerprint"),
            result_hash=value.get("result_hash"),
            run_manifest=value.get("run_manifest"),
            run_record=value.get("run_record"),
            artifact_locations=value.get("artifact_locations"),
        )










def validate_dataset(spec: DatasetSpec | dict[str, Any]) -> DatasetVerdict:
    """Validate a local Bar dataset using the shared Rust application use case."""
    return DatasetVerdict.from_dict(_invoke(native.app_validate_dataset, spec))


def preflight_backtest(spec: BacktestSpec | dict[str, Any]) -> BacktestPreflightResultV1:
    """Check local data and market-rule coverage without starting or writing a backtest."""
    return BacktestPreflightResultV1.from_dict(_invoke(native.app_preflight_backtest, spec))


def validate_strategy_execution_preflight_v1(
    strategy_manifest: Mapping[str, Any],
    execution_spec: Mapping[str, Any],
    *,
    purpose: Literal["run", "search", "diagnose"],
    target_strategy_id: str | None = None,
    split_plan: Mapping[str, Any] | None = None,
    require_dataset_snapshots: bool = False,
) -> dict[str, Any]:
    """Preflight a file strategy through the shared Rust application boundary.

    The result includes the Rust-validated Bar identities and row counts. Complete manifests fail
    closed on parameter, market, data-level, and warmup mismatches; partial manifests preserve
    the historical strategy behavior and explicitly report that no dataset checks were made.
    """
    return _invoke(
        native.app_validate_strategy_execution_preflight_v1,
        {
            "schema_version": 1,
            "strategy_manifest": strategy_manifest,
            "execution_spec": execution_spec,
            "purpose": purpose,
            "target_strategy_id": target_strategy_id,
            "split_plan": split_plan,
            "require_dataset_snapshots": require_dataset_snapshots,
        },
    )


def validate_strategy_project_v1(manifest: Mapping[str, Any]) -> dict[str, Any]:
    """Validate and canonicalize a project manifest through the Rust spec contract."""
    return _invoke(native.app_validate_strategy_project_v1, dict(manifest))


def plan_strategy_runtime_v1(
    runtime: Mapping[str, Any], worker_id: str | None = None
) -> dict[str, Any]:
    """Validate runtime config and select the same Strategy instance as the Rust worker."""
    return _invoke(native.app_plan_strategy_runtime_v1, {"runtime": dict(runtime), "worker_id": worker_id})


def run_backtest(spec: BacktestSpec | dict[str, Any]) -> BacktestOutcome:
    """Run the deterministic single-instrument Bar backtest."""
    return BacktestOutcome.from_dict(_invoke(native.app_run_backtest, spec))


def run_backtest_with_strategy(
    spec: BacktestSpec | dict[str, Any],
    strategy: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> BacktestOutcome:
    """Run Python strategy decisions inside the shared Rust Bar engine.

    Python supplies only a decision callback. Rust owns risk, OMS, matching, accounting,
    artifacts and replay verification. The source digest is part of the deterministic run
    identity; provide the SHA-256 of the exact strategy artifact being executed.
    """
    try:
        from qianxing_bridge.app import run_backtest_with_strategy as _run_strategy

        result = _run_strategy(
            _encode_payload(spec),
            strategy,
            strategy_id=strategy_id,
            strategy_version=strategy_version,
            source_sha256=source_sha256,
        )
        return BacktestOutcome.from_dict(result)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_backtest_with_strategy(
    spec: BacktestSpec | dict[str, Any],
    strategy: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[BacktestOutcome]:
    """Start a caller-authored strategy in the cooperative Rust RunHandle lifecycle."""
    try:
        from qianxing_bridge.app import start_backtest_with_strategy as _start_strategy

        native_handle = _start_strategy(
            _encode_payload(spec),
            strategy,
            strategy_id=strategy_id,
            strategy_version=strategy_version,
            source_sha256=source_sha256,
        )
        return RunHandle(native_handle, BacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_backtest_with_strategy_slots(
    spec: BacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> BacktestOutcome:
    """Run several identified Python callbacks in the strategy slots of a Bar portfolio.

    Each item contains ``strategy_id``, ``strategy_version``, ``source_sha256``, and
    ``strategy``. The Rust scheduler executes the callbacks in portfolio priority order;
    risk, OMS, matching, account ledger and replay verification remain shared Rust behavior.
    """
    try:
        from qianxing_bridge.app import run_backtest_with_strategy_slots as _run_slots

        return BacktestOutcome.from_dict(_run_slots(_encode_payload(spec), strategies))
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_backtest_with_strategy_slots(
    spec: BacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> RunHandle[BacktestOutcome]:
    """Start multiple identified Python callbacks on a cancellable Rust Bar portfolio."""
    try:
        from qianxing_bridge.app import start_backtest_with_strategy_slots as _start_slots

        native_handle = _start_slots(_encode_payload(spec), strategies)
        return RunHandle(native_handle, BacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_backtest(spec: BacktestSpec | dict[str, Any]) -> RunHandle[BacktestOutcome]:
    """Start a Bar backtest; matching and cancellation remain in the Rust engine."""
    try:
        native_handle = native.app_start_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, BacktestOutcome)


def verify_run(outcome: BacktestOutcome | dict[str, Any]) -> VerificationResult:
    """Verify the artifacts produced by :func:`run_backtest`."""
    value = asdict(outcome) if isinstance(outcome, BacktestOutcome) else outcome
    return VerificationResult.from_dict(_invoke(native.app_verify_run, value))


def read_run_report_v1(outcome: BacktestOutcome | dict[str, Any]) -> dict[str, Any]:
    """Read the shared, versioned bounded report core for a verified Bar run."""
    value = asdict(outcome) if isinstance(outcome, BacktestOutcome) else outcome
    return _invoke(native.app_read_run_report_v1, value)


def read_depth_run_report_v1(
    outcome: DepthBacktestOutcome | dict[str, Any],
) -> dict[str, Any]:
    """Read the shared, versioned bounded report core for a verified Depth run."""
    value = asdict(outcome) if isinstance(outcome, DepthBacktestOutcome) else outcome
    return _invoke(native.app_read_depth_run_report_v1, value)


def read_provider_run_report_v1(outcome: Any) -> dict[str, Any]:
    """Read a Provider Bar outcome and verify its outer manifest against shared run identity."""
    value = asdict(outcome) if is_dataclass(outcome) else outcome
    return _invoke(native.app_read_provider_backtest_report_v1, value)


def read_provider_depth_run_report_v1(outcome: Any) -> dict[str, Any]:
    """Read a Provider depth outcome and recompute its frozen input fingerprint."""
    value = asdict(outcome) if is_dataclass(outcome) else outcome
    return _invoke(native.app_read_provider_depth_backtest_report_v1, value)


def read_multi_account_report_v1(
    outcome: MultiAccountBacktestResult | MultiAccountDepthBacktestResult | dict[str, Any],
) -> dict[str, Any]:
    """Read the shared bounded Bar/Depth report for an independently funded account batch."""
    return _invoke(native.app_read_multi_account_report_v1, outcome)


def read_multi_account_joint_report_v1(
    outcome: MultiAccountJointBacktestOutcome | dict[str, Any],
    *,
    joint_account_event_pages: dict[str, dict[str, dict[str, int]]] | None = None,
) -> dict[str, Any]:
    """Read verified joint-account facts with independent exchange/account event pages."""
    if isinstance(outcome, dict) and "outcome" in outcome:
        unknown = set(outcome) - {"outcome", "joint_account_event_pages"}
        if unknown or joint_account_event_pages is not None:
            raise ValueError("joint report wrapper contains unknown fields or duplicate page options")
        joint_account_event_pages = outcome.get("joint_account_event_pages")
        outcome = outcome["outcome"]
    options = (
        None
        if joint_account_event_pages is None
        else {"joint_account_event_pages": joint_account_event_pages}
    )
    return _invoke(native.app_read_multi_account_joint_report_v1, outcome, options)


def read_multi_leg_report_facts_v1(
    outcome: MultiLegBacktestOutcome | dict[str, Any],
) -> dict[str, Any]:
    """Read replay-verified ledger and per-leg accounting facts for a multi-leg run."""
    return _invoke(native.app_read_multi_leg_report_facts_v1, outcome)


def read_multi_leg_research_report_v1(
    request: dict[str, Any],
) -> dict[str, Any]:
    """Read a complete bounded multi-leg report.

    The request is a versioned object containing ``outcome`` and an optional event ``page``.
    Equity/fill panels, execution assumptions, and run/data identities are verified together.
    """
    return _invoke(native.app_read_multi_leg_research_report_v1, request)


def read_multi_leg_event_report_page_v1(request: dict[str, Any]) -> dict[str, Any]:
    """Replay and verify a bounded page from a multi-leg Bar EventLog."""
    return _invoke(native.app_read_multi_leg_event_report_page_v1, request)


def read_multi_market_event_report_page_v1(request: dict[str, Any]) -> dict[str, Any]:
    """Replay and verify a bounded page from a multi-market EventLog.

    The request binds the event trace to its expected count, RunManifest digest, replay ledger,
    strategy-to-market mapping, and optional page. The reader validates the complete trace before
    returning the requested rows.
    """
    return _invoke(native.app_read_multi_market_event_report_page_v1, request)


def read_multi_market_depth_event_report_page_v1(request: dict[str, Any]) -> dict[str, Any]:
    """Read and replay-verify a bounded multi-market L1/L2 event page."""
    return _invoke(native.app_read_multi_market_depth_event_report_page_v1, request)


def read_multi_market_research_report_v1(request: dict[str, Any]) -> dict[str, Any]:
    """Read a fully verified, bounded shared-account multi-market Bar report."""
    return _invoke(native.app_read_multi_market_research_report_v1, request)


def read_multi_market_depth_research_report_v1(request: dict[str, Any]) -> dict[str, Any]:
    """Read a fully verified, bounded shared-account multi-market L1/L2 report."""
    return _invoke(native.app_read_multi_market_depth_research_report_v1, request)


def compare_runs(spec: CompareRunsSpec | dict[str, Any]) -> CompareRunsResult:
    """Rank completed runs from identical market data using the shared Rust use case."""
    return CompareRunsResult.from_dict(_invoke(native.app_compare_runs, spec))


def plan_risk_parity(spec: RiskParitySpec | dict[str, Any]) -> RiskParityResult:
    """Plan a deterministic equal-risk-contribution rebalance in the Rust core."""
    return RiskParityResult.from_dict(_invoke(native.app_plan_risk_parity, spec))


def plan_capital_allocation(spec: dict[str, Any]) -> dict[str, Any]:
    """Allocate a portfolio cash budget deterministically in the shared Rust core.

    Lower numeric priority is served first; strategy id breaks ties. This planner
    does not submit orders or claim to execute a shared portfolio backtest.
    """
    return _invoke(native.app_plan_capital_allocation, spec)


def plan_algo_execution(spec: dict[str, Any]) -> dict[str, Any]:
    """Plan TWAP/VWAP child orders through the shared Rust application use case."""
    return _invoke(native.app_plan_algo_execution, spec)


def run_experiment(spec: RunExperimentSpec | dict[str, Any]) -> RunExperimentResult:
    """Run a bounded Cartesian grid through Rust backtests and return their Rust comparison."""
    return RunExperimentResult.from_dict(_invoke(native.app_run_experiment, spec))


def _prepare_quick_research_spec(
    spec: RunExperimentSpec | RunMultiMarketExperimentSpec | dict[str, Any],
) -> dict[str, Any]:
    """Validate the guided OOS preset and apply the single-market baseline default in Rust."""
    return _invoke(native.app_prepare_quick_research_spec_v1, spec)


def run_experiment_with_strategy(
    spec: RunExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunExperimentResult:
    """Run each Bar parameter candidate with a fresh Python strategy on the shared Rust engine.

    ``strategy_factory(candidate_spec_dict)`` creates one strategy instance per candidate.
    Its ``on_event(context, event)`` output still passes through Rust validation, risk, OMS,
    matching, accounting and replay. Strategy source identity binds the experiment fingerprint.
    """
    from qianxing_bridge.app import run_experiment_with_strategy as _run_strategy_experiment

    return RunExperimentResult.from_dict(_run_strategy_experiment(
        _encode_payload(spec),
        strategy_factory,
        strategy_id=strategy_id,
        strategy_version=strategy_version,
        source_sha256=source_sha256,
    ))


def run_multi_leg_experiment(
    spec: RunMultiLegExperimentSpec | dict[str, Any],
) -> RunMultiLegExperimentResult:
    """Run a bounded grid through the shared Rust multi-leg backtest use case."""
    return RunMultiLegExperimentResult.from_dict(
        _invoke(native.app_run_multi_leg_experiment, spec)
    )


def run_multi_leg_experiment_with_strategy(
    spec: RunMultiLegExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunMultiLegExperimentResult:
    """Run each bounded grid candidate with a fresh Python strategy on the Rust engine.

    ``strategy_factory(candidate_spec_dict)`` is called once per candidate. Its returned object
    implements ``on_event(context, event)`` and must not be shared between candidate runs.
    """
    from qianxing_bridge.app import (
        run_multi_leg_experiment_with_strategy as _run_strategy_experiment,
    )
    return RunMultiLegExperimentResult.from_dict(_run_strategy_experiment(
        _encode_payload(spec), strategy_factory, strategy_id=strategy_id,
        strategy_version=strategy_version, source_sha256=source_sha256,
    ))


def run_depth_experiment(
    spec: RunDepthExperimentSpec | dict[str, Any],
) -> RunDepthExperimentResult:
    """Run Tick/OrderBook candidates through the same Rust depth engine."""
    return RunDepthExperimentResult.from_dict(_invoke(native.app_run_depth_experiment, spec))


def run_depth_experiment_with_strategy(
    spec: RunDepthExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunDepthExperimentResult:
    """Run each Tick/OrderBook parameter candidate with a fresh Python strategy.

    The candidate spec is supplied to the factory after Rust applies its parameter values.
    Callback decisions still pass through the shared Rust depth matching and accounting path.
    """
    from qianxing_bridge.app import (
        run_depth_experiment_with_strategy as _run_strategy_experiment,
    )

    return RunDepthExperimentResult.from_dict(_run_strategy_experiment(
        _encode_payload(spec), strategy_factory, strategy_id=strategy_id,
        strategy_version=strategy_version, source_sha256=source_sha256,
    ))


def start_depth_experiment(
    spec: RunDepthExperimentSpec | dict[str, Any],
) -> RunHandle[RunDepthExperimentResult]:
    """Start a cancellable Tick/OrderBook experiment in the Rust run lifecycle."""
    try:
        native_handle = native.app_start_depth_experiment(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunDepthExperimentResult)


def start_depth_experiment_with_strategy(
    spec: RunDepthExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[RunDepthExperimentResult]:
    """Start a cancellable Rust depth parameter experiment with custom strategy callbacks."""
    from qianxing_bridge.app import (
        start_depth_experiment_with_strategy as _start_strategy_experiment,
    )

    try:
        native_handle = _start_strategy_experiment(
            _encode_payload(spec), strategy_factory, strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
        )
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunDepthExperimentResult)


def run_depth_backtest(spec: DepthBacktestSpec | dict[str, Any]) -> DepthBacktestOutcome:
    """Run deterministic L1 Tick or L2 order-book matching in the shared Rust kernel."""
    return DepthBacktestOutcome.from_dict(_invoke(native.app_run_depth_backtest, spec))


def start_depth_backtest(spec: DepthBacktestSpec | dict[str, Any]) -> RunHandle[DepthBacktestOutcome]:
    """Start an L1 Tick or L2 OrderBook run with the shared Rust lifecycle."""
    try:
        native_handle = native.app_start_depth_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, DepthBacktestOutcome)


def run_depth_backtest_with_strategy(
    spec: DepthBacktestSpec | dict[str, Any],
    strategy: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> DepthBacktestOutcome:
    """Run a Python Strategy callback on the shared Rust Tick/OrderBook engines."""
    try:
        from qianxing_bridge.app import run_depth_backtest_with_strategy as _run_strategy

        value = _run_strategy(
            _encode_payload(spec),
            strategy,
            strategy_id=strategy_id,
            strategy_version=strategy_version,
            source_sha256=source_sha256,
        )
        return DepthBacktestOutcome.from_dict(value)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_depth_backtest_with_strategy_slots(
    spec: DepthBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> DepthBacktestOutcome:
    """Run multiple Python callbacks inside one Rust Tick/OrderBook portfolio ledger."""
    try:
        from qianxing_bridge.app import run_depth_backtest_with_strategy_slots as _run_slots

        value = _run_slots(_encode_payload(spec), strategies)
        return DepthBacktestOutcome.from_dict(value)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_multi_leg_backtest_with_strategy(
    spec: MultiLegBacktestSpec | dict[str, Any], strategy: Any, *,
    strategy_id: str, strategy_version: str, source_sha256: str,
) -> MultiLegBacktestOutcome:
    """Run Python-authored signal decisions through shared Rust two-leg engines."""
    try:
        from qianxing_bridge.app import run_multi_leg_backtest_with_strategy as _run_strategy
        value = _run_strategy(
            _encode_payload(spec), strategy, strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
        )
        return MultiLegBacktestOutcome.from_dict(value)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_leg_backtest_with_strategy(
    spec: MultiLegBacktestSpec | dict[str, Any], strategy: Any, *,
    strategy_id: str, strategy_version: str, source_sha256: str,
) -> RunHandle[MultiLegBacktestOutcome]:
    """Start a cancellable Python strategy run on Rust's two-leg lifecycle."""
    try:
        from qianxing_bridge.app import start_multi_leg_backtest_with_strategy as _start_strategy
        native_handle = _start_strategy(
            _encode_payload(spec), strategy, strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
        )
        return RunHandle(native_handle, MultiLegBacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_depth_backtest_with_strategy(
    spec: DepthBacktestSpec | dict[str, Any],
    strategy: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[DepthBacktestOutcome]:
    """Start a cancellable Python Strategy callback on the Rust depth RunHandle."""
    try:
        from qianxing_bridge.app import start_depth_backtest_with_strategy as _start_strategy

        native_handle = _start_strategy(
            _encode_payload(spec),
            strategy,
            strategy_id=strategy_id,
            strategy_version=strategy_version,
            source_sha256=source_sha256,
        )
        return RunHandle(native_handle, DepthBacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_depth_backtest_with_strategy_slots(
    spec: DepthBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> RunHandle[DepthBacktestOutcome]:
    """Start a cancellable Rust Tick/OrderBook portfolio with multiple Python callbacks."""
    try:
        from qianxing_bridge.app import start_depth_backtest_with_strategy_slots as _start_slots

        native_handle = _start_slots(_encode_payload(spec), strategies)
        return RunHandle(native_handle, DepthBacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_multi_leg_backtest(spec: MultiLegBacktestSpec | dict[str, Any]) -> MultiLegBacktestOutcome:
    """Run a two-leg Bar backtest via the shared Rust strategy and matching engines."""
    return MultiLegBacktestOutcome.from_dict(_invoke(native.app_run_multi_leg_backtest, spec))


@dataclass(frozen=True)
class MultiMarketBacktestOutcome:
    run_id: str
    account_id: str
    spec_fingerprint: str
    data_fingerprint: str
    shared_result_hash: str
    markets_total: int
    strategies_total: int
    successful_fills: int
    equity_points: int
    final_equity_raw: int
    return_bps: int
    max_drawdown_bps: int
    artifact_path: str

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiMarketBacktestOutcome":
        return cls(**value)


@dataclass(frozen=True)
class JointAccountBacktestResult:
    exchange_id: str
    account_id: str
    initial_cash_raw: int
    outcome: MultiMarketBacktestOutcome

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "JointAccountBacktestResult":
        return cls(
            exchange_id=value["exchange_id"],
            account_id=value["account_id"],
            initial_cash_raw=value["initial_cash_raw"],
            outcome=MultiMarketBacktestOutcome.from_dict(value["outcome"]),
        )


@dataclass(frozen=True)
class MultiAccountJointBacktestOutcome:
    run_id: str
    settlement_currency: str
    spec_fingerprint: str
    accounts_total: int
    markets_total: int
    initial_cash_raw: int
    final_equity_raw: int
    return_bps: int
    max_drawdown_bps: int
    successful_fills: int
    equity_path: str
    fills_path: str
    artifact_path: str
    accounts: tuple[JointAccountBacktestResult, ...]
    run_manifest_path: str | None = None
    result_hash: str | None = None
    run_record: str | None = None
    artifact_locations: dict[str, str] | None = None

    @classmethod
    def from_dict(cls, value: dict[str, Any]) -> "MultiAccountJointBacktestOutcome":
        payload = dict(value)
        payload["accounts"] = tuple(
            JointAccountBacktestResult.from_dict(item) for item in value["accounts"]
        )
        return cls(**payload)


def run_multi_market_backtest(
    spec: MultiMarketBacktestSpec | dict[str, Any],
) -> MultiMarketBacktestOutcome:
    """Run 1..32 markets through one deterministic Rust account ledger and event engine."""
    return MultiMarketBacktestOutcome.from_dict(
        _invoke(native.app_run_multi_market_backtest, spec)
    )


def run_multi_market_depth_backtest(
    spec: MultiMarketDepthBacktestSpec | dict[str, Any],
) -> MultiMarketDepthBacktestOutcome:
    return MultiMarketDepthBacktestOutcome.from_dict(
        _invoke(native.app_run_multi_market_depth_backtest, spec)
    )


def start_multi_market_depth_backtest(
    spec: MultiMarketDepthBacktestSpec | dict[str, Any],
) -> RunHandle[MultiMarketDepthBacktestOutcome]:
    try:
        native_handle = native.app_start_multi_market_depth_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiMarketDepthBacktestOutcome)


def run_multi_market_depth_backtest_with_strategy_slots(
    spec: MultiMarketDepthBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> MultiMarketDepthBacktestOutcome:
    try:
        from qianxing_bridge.app import run_multi_market_depth_backtest_with_strategy_slots as _run
        return MultiMarketDepthBacktestOutcome.from_dict(_run(_encode_payload(spec), strategies))
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_market_depth_backtest_with_strategy_slots(
    spec: MultiMarketDepthBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> RunHandle[MultiMarketDepthBacktestOutcome]:
    try:
        from qianxing_bridge.app import start_multi_market_depth_backtest_with_strategy_slots as _start
        return RunHandle(_start(_encode_payload(spec), strategies), MultiMarketDepthBacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_market_backtest(
    spec: MultiMarketBacktestSpec | dict[str, Any],
) -> RunHandle[MultiMarketBacktestOutcome]:
    """Start a cancellable N-market run owned by the shared Rust application layer."""
    try:
        native_handle = native.app_start_multi_market_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiMarketBacktestOutcome)


def run_multi_market_experiment(
    spec: RunMultiMarketExperimentSpec | dict[str, Any],
) -> RunMultiMarketExperimentResult:
    return RunMultiMarketExperimentResult.from_dict(
        _invoke(native.app_run_multi_market_experiment, spec)
    )


def start_multi_market_experiment(
    spec: RunMultiMarketExperimentSpec | dict[str, Any],
) -> RunHandle[RunMultiMarketExperimentResult]:
    try:
        native_handle = native.app_start_multi_market_experiment(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunMultiMarketExperimentResult)


def run_multi_market_depth_experiment(
    spec: RunMultiMarketDepthExperimentSpec | dict[str, Any],
) -> RunMultiMarketDepthExperimentResult:
    return RunMultiMarketDepthExperimentResult.from_dict(
        _invoke(native.app_run_multi_market_depth_experiment, spec)
    )


def start_multi_market_depth_experiment(
    spec: RunMultiMarketDepthExperimentSpec | dict[str, Any],
) -> RunHandle[RunMultiMarketDepthExperimentResult]:
    try:
        native_handle = native.app_start_multi_market_depth_experiment(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunMultiMarketDepthExperimentResult)


def run_multi_market_depth_experiment_with_strategy(
    spec: RunMultiMarketDepthExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunMultiMarketDepthExperimentResult:
    try:
        from qianxing_bridge.app import run_multi_market_depth_experiment_with_strategy as _run
        return RunMultiMarketDepthExperimentResult.from_dict(_run(
            _encode_payload(spec), strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
            factory=strategy_factory,
        ))
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_market_depth_experiment_with_strategy(
    spec: RunMultiMarketDepthExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[RunMultiMarketDepthExperimentResult]:
    try:
        from qianxing_bridge.app import start_multi_market_depth_experiment_with_strategy as _start
        native_handle = _start(
            _encode_payload(spec), strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
            factory=strategy_factory,
        )
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunMultiMarketDepthExperimentResult)


def run_multi_market_experiment_with_strategy(
    spec: RunMultiMarketExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunMultiMarketExperimentResult:
    try:
        from qianxing_bridge.app import run_multi_market_experiment_with_strategy as _run
        return RunMultiMarketExperimentResult.from_dict(_run(
            _encode_payload(spec), strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
            factory=strategy_factory,
        ))
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_market_experiment_with_strategy(
    spec: RunMultiMarketExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[RunMultiMarketExperimentResult]:
    try:
        from qianxing_bridge.app import start_multi_market_experiment_with_strategy as _start
        native_handle = _start(
            _encode_payload(spec), strategy_id=strategy_id,
            strategy_version=strategy_version, source_sha256=source_sha256,
            factory=strategy_factory,
        )
        return RunHandle(native_handle, RunMultiMarketExperimentResult)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_multi_market_backtest_with_strategy_slots(
    spec: MultiMarketBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> MultiMarketBacktestOutcome:
    """Run identified Python callbacks in declared market slots through the same Rust portfolio engine."""
    try:
        from qianxing_bridge.app import run_multi_market_backtest_with_strategy_slots as _run
        return MultiMarketBacktestOutcome.from_dict(_run(_encode_payload(spec), strategies))
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def start_multi_market_backtest_with_strategy_slots(
    spec: MultiMarketBacktestSpec | dict[str, Any],
    strategies: Sequence[Mapping[str, Any]],
) -> RunHandle[MultiMarketBacktestOutcome]:
    """Start a cancellable Rust shared-ledger N-market run with Python callback slots."""
    try:
        from qianxing_bridge.app import start_multi_market_backtest_with_strategy_slots as _start
        return RunHandle(_start(_encode_payload(spec), strategies), MultiMarketBacktestOutcome)
    except Exception as exc:
        raise _translate_native_error(exc) from exc


def run_multi_account_backtest(
    spec: MultiAccountBacktestSpec | dict[str, Any],
) -> MultiAccountBacktestResult:
    """Run isolated account Bar backtests through the shared Rust engine."""
    return MultiAccountBacktestResult.from_dict(
        _invoke(native.app_run_multi_account_backtest, spec)
    )


def run_multi_account_joint_backtest(
    spec: MultiAccountJointBacktestSpec | dict[str, Any],
) -> MultiAccountJointBacktestOutcome:
    """Run independently funded exchange portfolios and publish combined research artifacts."""
    return MultiAccountJointBacktestOutcome.from_dict(
        _invoke(native.app_run_multi_account_joint_backtest, spec)
    )


def start_multi_account_joint_backtest(
    spec: MultiAccountJointBacktestSpec | dict[str, Any],
) -> RunHandle[MultiAccountJointBacktestOutcome]:
    try:
        native_handle = native.app_start_multi_account_joint_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiAccountJointBacktestOutcome)


def start_multi_account_backtest(
    spec: MultiAccountBacktestSpec | dict[str, Any],
) -> RunHandle[MultiAccountBacktestResult]:
    """Start a cancellable isolated-account batch in the shared Rust kernel."""
    try:
        native_handle = native.app_start_multi_account_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiAccountBacktestResult)


def run_multi_account_depth_backtest(
    spec: MultiAccountDepthBacktestSpec | dict[str, Any],
) -> MultiAccountDepthBacktestResult:
    return MultiAccountDepthBacktestResult.from_dict(
        _invoke(native.app_run_multi_account_depth_backtest, spec)
    )


def start_multi_account_depth_backtest(
    spec: MultiAccountDepthBacktestSpec | dict[str, Any],
) -> RunHandle[MultiAccountDepthBacktestResult]:
    from qianxing_bridge import native

    try:
        native_handle = native.app_start_multi_account_depth_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiAccountDepthBacktestResult)


def start_multi_leg_backtest(
    spec: MultiLegBacktestSpec | dict[str, Any],
) -> RunHandle[MultiLegBacktestOutcome]:
    """Start a cancellable two-leg Rust backtest."""
    try:
        native_handle = native.app_start_multi_leg_backtest(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, MultiLegBacktestOutcome)


def verify_depth_run(outcome: DepthBacktestOutcome | dict[str, Any]) -> VerificationResult:
    """Verify the persisted artifacts of an L1/L2 depth run through Rust."""
    value = asdict(outcome) if isinstance(outcome, DepthBacktestOutcome) else outcome
    return VerificationResult.from_dict(_invoke(native.app_verify_depth_run, value))


def start_experiment(spec: RunExperimentSpec | dict[str, Any]) -> RunHandle[RunExperimentResult]:
    """Start a Rust parameter experiment with candidate and Bar-loop cancellation."""
    try:
        native_handle = native.app_start_experiment(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunExperimentResult)


def start_experiment_with_strategy(
    spec: RunExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[RunExperimentResult]:
    """Start a cancellable experiment with a fresh Python strategy per Rust candidate."""
    from qianxing_bridge.app import start_experiment_with_strategy as _start_strategy_experiment

    try:
        native_handle = _start_strategy_experiment(
            _encode_payload(spec),
            strategy_factory,
            strategy_id=strategy_id,
            strategy_version=strategy_version,
            source_sha256=source_sha256,
        )
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunExperimentResult)


def start_multi_leg_experiment(
    spec: RunMultiLegExperimentSpec | dict[str, Any],
) -> RunHandle[RunMultiLegExperimentResult]:
    """Start a cancellable Rust multi-leg parameter experiment."""
    try:
        native_handle = native.app_start_multi_leg_experiment(_encode_payload(spec))
    except Exception as exc:
        raise _translate_native_error(exc) from exc
    return RunHandle(native_handle, RunMultiLegExperimentResult)


def start_multi_leg_experiment_with_strategy(
    spec: RunMultiLegExperimentSpec | dict[str, Any],
    strategy_factory: Any,
    *,
    strategy_id: str,
    strategy_version: str,
    source_sha256: str,
) -> RunHandle[RunMultiLegExperimentResult]:
    """Start a cancellable Rust experiment with one fresh Python strategy per candidate."""
    from qianxing_bridge.app import (
        start_multi_leg_experiment_with_strategy as _start_strategy_experiment,
    )
    native_handle = _start_strategy_experiment(
        _encode_payload(spec), strategy_factory, strategy_id=strategy_id,
        strategy_version=strategy_version, source_sha256=source_sha256,
    )
    return RunHandle(native_handle, RunMultiLegExperimentResult)













def doctor() -> dict[str, Any]:
    """Report the installed SDK/native/CLI compatibility through the diagnostics service."""
    return _sdk_doctor()

def __getattr__(name: str) -> Any:
    """Load client implementations lazily while preserving ``qianxing.app`` imports."""
    if name in {"AppClient", "RemoteRunHandle"}:
        from .client_remote import AppClient, RemoteRunHandle

        globals().update(AppClient=AppClient, RemoteRunHandle=RemoteRunHandle)
        return globals()[name]
    if name in {"TradeCommand", "TradeWorkflowClient", "PaperClient", "LiveClient"}:
        from .client_trading import LiveClient, PaperClient, TradeCommand, TradeWorkflowClient

        globals().update(
            TradeCommand=TradeCommand,
            TradeWorkflowClient=TradeWorkflowClient,
            PaperClient=PaperClient,
            LiveClient=LiveClient,
        )
        return globals()[name]
    if name == "AsyncCoreClient":
        from .client_local import AsyncCoreClient, AsyncRunHandle, RunEvent, RunHandle

        globals().update(
            AsyncCoreClient=AsyncCoreClient,
            AsyncRunHandle=AsyncRunHandle,
            RunEvent=RunEvent,
            RunHandle=RunHandle,
        )
        return AsyncCoreClient
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
