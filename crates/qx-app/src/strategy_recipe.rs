//! Versioned, actionable recipes for the built-in strategy catalog.
//!
//! Recipes are generated from the same strategy kinds and signal-knob defaults as the
//! execution kernel. They explain required inputs and risk/cost checks; they do not promise
//! a profitable configuration or silently authorize a live product.

use qx_strategy::{builtin_signal::BuiltinSignalKnob, BuiltinStrategyKind};
use serde::{Deserialize, Serialize};

pub const BUILTIN_STRATEGY_RECIPE_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyRecipeParameter {
    pub name: String,
    pub config_key: Option<String>,
    pub default_value: i64,
    /// Lowest accepted value for configurable signal knobs; `None` means fixed by the kernel.
    pub minimum_inclusive: Option<i64>,
    /// Highest accepted value where the strategy contract defines an explicit ceiling.
    pub maximum_inclusive: Option<i64>,
    /// Name of an exclusive relational upper bound, when enforced by the kernel.
    pub exclusive_less_than: Option<String>,
    pub unit: String,
    pub configurable: bool,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinStrategyRecipe {
    pub id: String,
    pub name: String,
    pub family: String,
    pub description: String,
    /// Stable data contract describing whether one or two aligned instrument series are needed.
    pub market_scope: String,
    pub market_suitability: Vec<String>,
    pub required_inputs: Vec<String>,
    pub signal_parameters: Vec<StrategyRecipeParameter>,
    pub cost_inputs: Vec<String>,
    pub fee_slippage_assumptions: Vec<String>,
    pub risk_notes: Vec<String>,
    pub validation_notes: Vec<String>,
    pub live_use_restrictions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinStrategyRecipeCatalog {
    pub schema_version: u32,
    pub recipes: Vec<BuiltinStrategyRecipe>,
}

pub fn builtin_strategy_recipe_catalog() -> BuiltinStrategyRecipeCatalog {
    BuiltinStrategyRecipeCatalog {
        schema_version: BUILTIN_STRATEGY_RECIPE_SCHEMA_VERSION,
        recipes: BuiltinStrategyKind::ALL
            .into_iter()
            .map(recipe_for)
            .collect(),
    }
}

fn recipe_for(kind: BuiltinStrategyKind) -> BuiltinStrategyRecipe {
    let is_multi_leg = kind.needs_reference_leg();
    let mut cost_inputs = vec![
        "maker/taker fee schedule".to_string(),
        "slippage assumption".to_string(),
        "execution model and bar timing".to_string(),
    ];
    let mut risk_notes = vec![
        "内置默认 sizing 是固定目标数量，不代表账户风险预算；运行前应设置仓位上限和单笔风险规则。"
            .to_string(),
        "现货 Cash 按账户能力限制卖出；做空需要产品、权限、持仓模式和 RiskGate 全部通过。"
            .to_string(),
    ];
    if is_multi_leg {
        cost_inputs.push("funding, borrow, and settlement costs for each leg".to_string());
        risk_notes.push(
            "双腿信号不等于原子成交；须评估时间对齐、部分成交、腿间滑点和对冲失败。".to_string(),
        );
    }
    let mut validation_notes = vec![
        "用未参与参数选择的验证区间复核；没有 OOS 证据时只视为样例，不代表策略有效。".to_string(),
        "先核对数据连续性、未闭合 Bar、市场规格和费用版本，再解释结果。".to_string(),
    ];
    if is_multi_leg {
        validation_notes.push("两腿必须使用可对齐的时间戳和各自市场规格。".to_string());
    }

    let mut market_suitability = vec![
        "仅适用于时间戳、OHLCV 字段和成交量语义已核验的数据；策略代码不验证数据授权、交易时段或行情质量。".to_string(),
        "模板不按 ticker 推断资产类别和市场规则；请显式核对标的、结算币种、价格精度、数量步长和市场规格。".to_string(),
    ];
    if is_multi_leg {
        market_suitability.push(
            "两腿必须属于可比较的资产/合约关系，并按时间戳、计价币种和各自市场规则对齐；它们不是原子订单。".to_string(),
        );
    } else {
        market_suitability.push(
            "单标的信号可用于 OHLCV 研究，但不代表任何现货、股票或衍生品产品已经适配；做空需显式配置产品权限与风险门禁。".to_string(),
        );
    }

    let fee_slippage_assumptions = vec![
        "本配方不预置通用费率或滑点百分比。若运行配置未提供显式费用/执行成本，系统会沿用兼容默认口径；这不代表真实成本已建模。".to_string(),
        "对照目标交易所和产品填写 maker/taker 费率、滑点/撮合模型及 Bar 时点假设；使用一跳滑点时还需匹配已核验的价格 tick。".to_string(),
    ];

    let live_use_restrictions = vec![
        "本配方只用于本地回测和 Paper 研究；模板和信号本身不授予实盘交易权限。".to_string(),
        "在实盘前必须完成对应交易所/产品/账户模式的授权沙箱验收，配置可解释的仓位与亏损上限、保护措施和 kill switch，并完成样本外及 Paper 验证。任一项缺失都不得晋级实盘。".to_string(),
    ];

    BuiltinStrategyRecipe {
        id: format!("builtin.{}.v1", kind.name()),
        name: kind.name().to_string(),
        family: strategy_family(kind).to_string(),
        description: kind.description().to_string(),
        market_scope: if is_multi_leg {
            "aligned_two_instrument_ohlcv".into()
        } else {
            "single_instrument_ohlcv".into()
        },
        market_suitability,
        required_inputs: if is_multi_leg {
            vec!["primary_bar_series".into(), "reference_bar_series".into()]
        } else {
            vec!["bar_series".into()]
        },
        signal_parameters: signal_parameters(kind),
        cost_inputs,
        fee_slippage_assumptions,
        risk_notes,
        validation_notes,
        live_use_restrictions,
    }
}

fn strategy_family(kind: BuiltinStrategyKind) -> &'static str {
    use BuiltinStrategyKind::*;
    match kind {
        SmaCross | EmaCross | Macd | AtrTrend | KeltnerTrend => "trend",
        Rsi | Bollinger | MeanReversion | VwapReversion => "mean_reversion",
        DonchianBreakout | VolatilityBreakout => "breakout",
        Momentum => "momentum",
        Grid => "grid",
        PairsArbitrage | BasisArbitrage | CrossVenueArbitrage | SpotFuturesArbitrage => "arbitrage",
    }
}

fn signal_parameters(kind: BuiltinStrategyKind) -> Vec<StrategyRecipeParameter> {
    if kind == BuiltinStrategyKind::Macd {
        return [
            ("fast_period", 12, "bars", "内核固定的 MACD 快速 EMA 周期。"),
            ("slow_period", 26, "bars", "内核固定的 MACD 慢速 EMA 周期。"),
            (
                "signal_period",
                9,
                "bars",
                "内核固定的 MACD 信号 EMA 周期。",
            ),
        ]
        .into_iter()
        .map(
            |(name, default_value, unit, description)| StrategyRecipeParameter {
                name: name.into(),
                config_key: None,
                default_value,
                minimum_inclusive: None,
                maximum_inclusive: None,
                exclusive_less_than: None,
                unit: unit.into(),
                configurable: false,
                description: description.into(),
            },
        )
        .collect();
    }

    kind.signal_knobs()
        .iter()
        .map(|knob| {
            let description = match knob {
                BuiltinSignalKnob::FastWindow => "快速计算窗口；须小于慢速窗口。",
                BuiltinSignalKnob::SlowWindow => "慢速计算窗口；需要足够长的预热数据。",
                BuiltinSignalKnob::Period => "该策略使用的指标/观察周期。",
                BuiltinSignalKnob::ThresholdBps => "信号阈值；1 bp = 0.01%。",
            };
            StrategyRecipeParameter {
                name: knob.field().to_string(),
                config_key: Some(knob.config_key().to_string()),
                default_value: i64::try_from(knob.default_value())
                    .expect("built-in signal defaults fit recipe i64"),
                minimum_inclusive: Some(
                    i64::try_from(knob.minimum_value())
                        .expect("built-in signal minimums fit recipe i64"),
                ),
                maximum_inclusive: knob.maximum_value().map(|value| {
                    i64::try_from(value).expect("built-in signal maximums fit recipe i64")
                }),
                exclusive_less_than: knob.exclusive_less_than().map(str::to_string),
                unit: knob.unit().into(),
                configurable: true,
                description: description.into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_strategy_has_a_complete_recipe_with_kernel_defaults() {
        let catalog = builtin_strategy_recipe_catalog();
        assert_eq!(catalog.schema_version, 2);
        assert_eq!(catalog.recipes.len(), BuiltinStrategyKind::ALL.len());
        for (recipe, kind) in catalog.recipes.iter().zip(BuiltinStrategyKind::ALL) {
            assert_eq!(recipe.name, kind.name());
            assert_eq!(recipe.id, format!("builtin.{}.v1", kind.name()));
            assert!(!recipe.description.is_empty());
            assert!(!recipe.cost_inputs.is_empty());
            assert!(!recipe.market_scope.is_empty());
            assert!(!recipe.market_suitability.is_empty());
            assert!(!recipe.fee_slippage_assumptions.is_empty());
            assert!(!recipe.risk_notes.is_empty());
            assert!(!recipe.validation_notes.is_empty());
            assert!(!recipe.live_use_restrictions.is_empty());
            assert_eq!(
                recipe.required_inputs.len(),
                if kind.needs_reference_leg() { 2 } else { 1 }
            );
            if kind == BuiltinStrategyKind::Macd {
                assert_eq!(recipe.signal_parameters.len(), 3);
                assert!(recipe
                    .signal_parameters
                    .iter()
                    .all(|parameter| !parameter.configurable
                        && parameter.config_key.is_none()
                        && parameter.minimum_inclusive.is_none()
                        && parameter.maximum_inclusive.is_none()));
            } else {
                assert_eq!(recipe.signal_parameters.len(), kind.signal_knobs().len());
                for (parameter, knob) in recipe.signal_parameters.iter().zip(kind.signal_knobs()) {
                    assert_eq!(parameter.default_value, knob.default_value() as i64);
                    assert_eq!(
                        parameter.minimum_inclusive,
                        Some(knob.minimum_value() as i64)
                    );
                    assert_eq!(
                        parameter.maximum_inclusive,
                        knob.maximum_value().map(|value| value as i64)
                    );
                    assert_eq!(
                        parameter.exclusive_less_than.as_deref(),
                        knob.exclusive_less_than()
                    );
                }
            }
        }
        assert!(catalog
            .recipes
            .iter()
            .filter(|recipe| recipe.family == "arbitrage")
            .all(|recipe| recipe.required_inputs.len() == 2));
    }

    #[test]
    fn research_guidance_names_compatibility_costs_and_live_restrictions() {
        let catalog = builtin_strategy_recipe_catalog();
        for recipe in &catalog.recipes {
            assert!(recipe
                .fee_slippage_assumptions
                .iter()
                .any(|note| note.contains("兼容默认口径")));
            assert!(recipe
                .live_use_restrictions
                .iter()
                .any(|note| note.contains("不得晋级实盘")));
        }
        let sma = catalog
            .recipes
            .iter()
            .find(|recipe| recipe.name == "sma_cross")
            .unwrap();
        assert_eq!(sma.market_scope, "single_instrument_ohlcv");
        assert_eq!(sma.signal_parameters[0].minimum_inclusive, Some(1));
        assert_eq!(
            sma.signal_parameters[0].exclusive_less_than.as_deref(),
            Some("slow_window")
        );
    }
}
