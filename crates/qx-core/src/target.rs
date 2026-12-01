//! 目标仓位：策略信号经组合层净额后的唯一目标表示（V10 §4.8 概念单点化）。
//!
//! 历史上 `qx-zhenlu` 与 `qx-portfolio` 各定义了一份 `TargetPosition`，字段与
//! 职责逐步漂移。本模块是唯一权威定义：`qx-zhenlu`（信号归并）与
//! `qx-portfolio`（调仓计划）都只引用这里的类型，不再各自持有一份。

use crate::InstrumentId;
use serde::{Deserialize, Serialize};

/// One strategy's contribution to a net target.
///
/// `confidence_raw` is an opaque strategy-defined diagnostic value. Its unit and scale are
/// not comparable across strategies; it is retained for inspection and never changes order
/// sizing, priority, or authorization.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SignalContribution {
    pub strategy_id: String,
    pub signal_id: u64,
    pub target_qty: i128,
    pub confidence_raw: i128,
    pub priority: i32,
}

/// 组合层净额后的目标仓位。
///
/// `source_signals` 是兼容用的信号 ID 投影；不同策略可以复用同一 ID，因此它本身不是
/// 完整身份。`source_signal_details` 才是权威归因，保留每个来源的策略身份、数量、优先级
/// 和原样 confidence。纯机械推导（如兼容路径）两个列表都为空，不得伪造来源。
/// 旧序列化数据缺少 `source_signal_details` 时按空列表读取。
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct TargetPosition {
    pub instrument: InstrumentId,
    pub target_qty: i128,
    pub source_signals: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_signal_details: Vec<SignalContribution>,
}

impl TargetPosition {
    /// 单目标便捷构造：无信号谱系（如策略契约兼容路径的直接目标）。
    pub fn single(instrument: InstrumentId, target_qty: i128) -> Self {
        Self {
            instrument,
            target_qty,
            source_signals: Vec::new(),
            source_signal_details: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 兼容路径的空谱系是"没算过"的声明，不是伪造出来的来源；序列化后仍必须是空列表。
    #[test]
    fn single_target_declares_no_lineage() {
        let target = TargetPosition::single(InstrumentId::parse("600000.XSHG").unwrap(), 100);
        assert!(target.source_signals.is_empty());
        let round_trip: TargetPosition =
            serde_json::from_str(&serde_json::to_string(&target).unwrap()).unwrap();
        assert_eq!(round_trip, target);
        assert!(round_trip.source_signals.is_empty());
        assert!(round_trip.source_signal_details.is_empty());
    }

    #[test]
    fn legacy_target_payload_without_signal_details_remains_readable() {
        let instrument = InstrumentId::parse("600000.XSHG").unwrap();
        let legacy = serde_json::json!({
            "instrument": instrument,
            "target_qty": 100,
            "source_signals": [7]
        });
        let target: TargetPosition = serde_json::from_value(legacy).unwrap();
        assert_eq!(target.source_signals, vec![7]);
        assert!(target.source_signal_details.is_empty());
    }
}
