use super::{
    AppError, AppErrorCategory, BacktestMarginConfig, BuiltinStrategySpec, PortfolioBacktestConfig,
    ProtectiveExitSpec, BACKTEST_SPEC_SCHEMA_VERSION,
};
use qx_core::{ExactDecimal, MakerTakerFeeSchedule, MarginMode, TradingInstrumentSpec};
use qx_xingban::{AshareRuleConfig, ExecutionCostRules};
use serde::{Deserialize, Serialize};
/// `RunBacktest` 的输入。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BacktestSpec {
    pub schema_version: u32,
    /// 运行身份。同时是**correlation id**：报错、产物、日志三处用它对齐。
    pub run_id: String,
    pub instrument: String,
    pub bars_path: String,
    /// 结算币种。它决定现金腿落在哪本账簿，所以必填——不给默认值。
    pub settlement_currency: String,
    /// 本金（定点原值）。V11 Q72 之后这是必答题：藏在默认值里会让整条收益率
    /// 压在一个调用方毫不知情的常数上。
    pub initial_cash_raw: i128,
    /// Version 2 scale-aware capital. `initial_cash_raw` remains its toward-zero 1e-9 projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_cash_exact: Option<ExactDecimal>,
    pub seed: u64,
    /// 产物目录。四份核心产物（`*.run.json` / `*.summary.json` / `*.equity.csv` / `*.fills.csv`）
    /// 都落在它下面。
    pub output_dir: String,
    /// Ledger/account ownership for this run. Omitted legacy specs use `app`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Frozen venue market contract used by the shared Bar matching, risk, margin and ledger path.
    /// Omitted legacy specs keep their historical compatibility semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_spec: Option<TradingInstrumentSpec>,
    /// Explicit strategy-research asset taxonomy; never inferred from a ticker symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_class: Option<String>,
    /// Explicit margin semantics supplied by a venue snapshot; omitted specs keep app defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_model: Option<BacktestMarginConfig>,
    /// Frozen maker/taker schedule used by the shared Rust matching and accounting path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_schedule: Option<MakerTakerFeeSchedule>,
    /// Validated execution cost rules, including latency. Omitted legacy specs keep zero latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_cost_rules: Option<ExecutionCostRules>,
    /// Optional preloaded A-share rule snapshot; paths and external data loading stay at the facade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ashare_rules: Option<AshareRuleConfig>,
    /// Optional OHLCV-compatible fill model; unsupported book-only models are not representable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_model: Option<BacktestFillModel>,
    /// Maximum cumulative market-volume participation for all fills on each Bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bar_volume_participation_bps: Option<u16>,
    /// Optional static order risk rules; product-derived constraints remain implicit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk_rules: Option<BacktestRiskRules>,
    /// Optional short-selling permission override from a runtime product/margin policy.
    /// Omitted specs derive it from `market_spec`; missing specs retain conservative spot behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_short: Option<bool>,
    pub strategy: BuiltinStrategySpec,
    /// Optional deterministic same-account strategy basket. Omitted specs keep
    /// their historical single-strategy behavior and JSON shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portfolio: Option<PortfolioBacktestConfig>,
    /// Optional position-level protective exits, evaluated on completed bars
    /// and routed through the same OMS/risk/matching path as strategy orders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protective_exit: Option<ProtectiveExitSpec>,
}
impl BacktestSpec {
    /// Construct the backward-compatible v1 raw-capital spec. Use
    /// [`Self::with_initial_cash_exact`] to select the scale-aware v2 contract.
    pub fn new(
        dataset: BacktestDatasetInput,
        settlement_currency: impl Into<String>,
        initial_cash_raw: i128,
        seed: u64,
        output_dir: impl Into<String>,
        strategy: BuiltinStrategySpec,
    ) -> Self {
        Self {
            schema_version: BACKTEST_SPEC_SCHEMA_VERSION,
            run_id: dataset.run_id,
            instrument: dataset.instrument,
            bars_path: dataset.bars_path,
            settlement_currency: settlement_currency.into(),
            initial_cash_raw,
            initial_cash_exact: None,
            seed,
            output_dir: output_dir.into(),
            account_id: None,
            market_spec: None,
            asset_class: None,
            margin_model: None,
            fee_schedule: None,
            execution_cost_rules: None,
            ashare_rules: None,
            fill_model: None,
            max_bar_volume_participation_bps: None,
            risk_rules: None,
            allow_short: None,
            strategy,
            portfolio: None,
            protective_exit: None,
        }
    }

    /// Resolve short permission with the same product/margin rules used by runtime.
    /// Missing market identity and Cash mode fail closed; spot margin requires an
    /// explicit permission in addition to a margin-capable market spec.
    pub fn allows_short(&self) -> bool {
        let Some(market) = self.market_spec.as_ref() else {
            return false;
        };
        let margin_mode = match self.margin_model.as_ref() {
            Some(super::BacktestMarginConfig::NoMargin) => MarginMode::Cash,
            _ => market.margin_mode_default(),
        };
        qx_core::short_selling_enabled(market.product, margin_mode, self.allow_short)
    }

    /// 形状自检。**只查"这份 spec 自己站不站得住"**，不碰磁盘。
    pub fn validate(&self) -> Result<(), AppError> {
        super::backtest_validation::validate(self)
    }

    /// Select the scale-aware v2 capital contract and keep its compatibility projection in sync.
    pub fn with_initial_cash_exact(mut self, amount: ExactDecimal) -> Result<Self, AppError> {
        self.schema_version = super::BACKTEST_SPEC_EXACT_SCHEMA_VERSION;
        self.initial_cash_raw = amount
            .checked_mul_at_scale(ExactDecimal::ONE, 9, qx_core::DecimalRounding::TowardZero)
            .and_then(|projected| projected.to_raw(9).ok())
            .ok_or_else(|| {
                AppError::new(
                    super::AppErrorCategory::InvalidInput,
                    "BacktestSpec.initial_cash_exact 无法投影到 1e-9 兼容范围",
                )
            })?;
        self.initial_cash_exact = Some(amount);
        Ok(self)
    }

    /// Bind the canonical builtin strategy declaration owned by the runtime into this request.
    /// The conversion stays in qx-app so CLI/service adapters cannot drift on kind or sizing fields.
    pub fn with_builtin_strategy_config(
        mut self,
        strategy: &qx_strategy::BuiltinStrategyConfig,
    ) -> Result<Self, AppError> {
        self.strategy = BuiltinStrategySpec::from_strategy_config(strategy)?;
        Ok(self)
    }

    /// 从 JSON 读入（严格：多余键即拒）。
    pub fn from_json(payload: &str) -> Result<Self, AppError> {
        serde_json::from_str(payload).map_err(|error| {
            AppError::new(
                AppErrorCategory::InvalidInput,
                format!("BacktestSpec JSON 无效: {error}"),
            )
        })
    }

    /// 稳定 JSON 形态（规范化输出，供三个入口逐字节比对）。
    pub fn to_json(&self) -> Result<String, AppError> {
        serde_json::to_string(self).map_err(|error| {
            AppError::new(
                AppErrorCategory::InternalInvariant,
                format!("BacktestSpec 序列化失败: {error}"),
            )
        })
    }
}

/// Declarative static risk rules for a shared Bar backtest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BacktestRiskRules {
    #[serde(default = "default_backtest_risk_version")]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_qty_raw: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_notional_raw: Option<i128>,
    #[serde(default)]
    pub no_short: bool,
}

fn default_backtest_risk_version() -> String {
    "runtime-risk-v1".into()
}

/// Fill models whose assumptions can be expressed with OHLCV Bars.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacktestFillModel {
    NextBarOpen,
    BestPrice,
    OneTickSlippage,
}

/// Identity and input paths for one Bar backtest. Kept together because each field names the same
/// dataset/run boundary and must travel consistently into manifests and replay verification.
pub struct BacktestDatasetInput {
    pub run_id: String,
    pub instrument: String,
    pub bars_path: String,
}
