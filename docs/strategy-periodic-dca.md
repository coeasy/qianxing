# 定额定投 Python 策略模板

`qianxing_strategy.PeriodicQuoteDca` 提供一个可复用的单标的、只买入、Bar 驱动的定额定投研究模板。它声明适用于显式市场规格的加密现货，并要求运行环境支持持久检查点。

```python
from qianxing_strategy import PeriodicQuoteDca

strategy = PeriodicQuoteDca({
    "parameters": {
        "quote_budget": "25",        # 每个买入时点的报价币预算
        "quantity_step": "0.001",    # 从现货市场规格显式填写
        "interval_bars": 24,          # 每观察到 24 根 Bar 触发一次
        "max_contributions": 12,      # 最多发出 12 个买入意图
    }
})
```

Runtime 中可直接引用 wheel 内的模块，不必复制策略源文件：

```json
{
  "strategy": {
    "live_enabled": false,
    "python_module": "qianxing_strategy.dca",
    "python_strategy_spec": {
      "data_level": "bar",
      "warmup_bars": 0,
      "parameters": {
        "quote_budget": "25",
        "quantity_step": "0.001",
        "interval_bars": 24,
        "max_contributions": 12
      }
    }
  }
}
```

请先用 `qx-cli runtime-check <配置>` 核对显式 spot 市场规格、行情/执行 worker、风险规则与持久化后端。该检查只验证配置，不会连接交易所或发送订单；从 Paper 升级到 live 仍需单独完成逐交易所 sandbox 验收。

每个触发点用当前 Bar 收盘价计算基础币数量，并按 `quantity_step` 向下取整。金额和价格均用精确十进制处理，不经过二进制浮点。数量步长、标的精度、费用、滑点、最小名义金额和风险上限仍须与具体交易所/产品的已核验规格一致。

`max_contributions` 限制发出的订单意图数，不代表成交数。被风险规则拒绝或部分成交的意图不会补发；策略不追赶缺失的计划时点，不卖出，也不提供止盈、止损或收益保证。回测中报价币预算按 Bar 收盘价换算为基础币数量；实盘成交价、费用和滑点可能使最终花费不同。此模板未通过任何交易所 sandbox 或实盘验收，应先用于回测和 Paper，并为对应账户配置独立的资金与亏损上限。

策略实例只接受一个标的，并在检查点中保存 Bar 游标、贡献次数及 intent/request 序号；Runtime 首次启动会回放行情快照以初始化策略，但本模板只从该批最新 Bar 开始计算定投周期，不会把历史周期当成待补订单。重复 Bar 会被抑制，非单调 Bar、配置变化后的旧检查点、无法买入一个数量步长的预算均明确报错。检查点与执行游标的最终原子恢复语义由 Runtime 宿主负责。
