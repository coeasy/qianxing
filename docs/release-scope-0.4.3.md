# Qianxing v0.4.3 发布范围与验收记录

状态：**v0.4.3 已正式发布。** 本文保留候选范围与验收过程记录；最终渠道状态和异常恢复见文末“正式发布记录”。

本版本将已合入 `main`、但不包含在 v0.4.2 发行件中的回测 / Paper 改进交付到 Python、Rust、CLI、C++ SDK 与 Web Console 安装渠道。它继续限定为研究、回测和本地 Paper 产品版本。

## 候选功能

- **更短的首跑路径：** Rust CLI 和 Python wheel 支持本地 Paper 首跑与版本化机器结果合同；Python `qianxing strategy` 可调用与 wheel 严格同版本的内置 Rust 策略目录、模板生成和回测；Python `quickstart --profile builtin` 一条命令生成内置策略离线回测、HTML 报告和 EvidenceBundle；策略目录和 `strategy init` 支持 JSON 输出及信号参数配置；机器目录与生成的 README 均暴露内核同源的默认值、最低有效值、单位和参数关系，并公布 MACD 固定窗口；`init --profile multi-venue` 复用生成的双腿 BarFrame 与市场规格输出可运行的 `multi-builtin` 命令；策略目录和生成的 README 共用研究范围与限制说明。
- **多交易所策略首跑：** Rust CLI 与 Python wheel 的 `quickstart --profile multi-venue` 一条命令完成离线双腿套利回测、组合报告和 EvidenceBundle 校验；Python 端复核运行结果身份、报告/证据文件边界与离线状态。组合摘要使用双腿合并权益曲线并保留来源明细。
- **更快的集成：** Rust SDK README quickstart 纳入编译验收；Python 运行结果通过结构化合同传递，不再解析人类日志；Console 支持教学样例首跑和显式生成公开行情 Provider 配置。
- **研究结果更易复核：** Tick/OrderBook 策略搜索可生成 HTML 报告；排名、权益曲线和时间戳从已验证的深度运行产物读取，报告保留排名依据，不会把不匹配的 CSV 列误当成时间戳。Python SDK 也可把 Rust 核验通过的独立多账户 Bar/Depth 批次写成离线 HTML，按账户和状态筛选，逐账户查看有界权益与成交样本，并导出样本 CSV；报告保留各账户独立资金，不伪造跨币种折算或资金池。
- **Console 运维总览：** 只读汇总服务健康、账户快照、最近收到的实时事件、持久化对账报告与策略 worker 阻塞原因；账户快照显示 `as_of` 年龄，事件摘要显示来源、序号与浏览器接收年龄；缺失或不完整事实显示为未知，分面刷新失败不会抹掉已经读取成功的面板。
- **运行时能力与产品矩阵对齐：** CI 交叉检查 Binance Spot/CCXT adapter 实际使用的 scalar order gates 与产品能力目录；OCO 保持独立订单组范围。C++ 示例回退依赖固定版本和 SHA-256 的源码归档。
- **更完整的只读行情研究：** CLI/Python 首跑覆盖 OKX、Bitget、Binance 永续及 Binance Spot 公共 K 线，并生成可复核回测报告；这些路径不读取私有凭据、不提交订单。
- **回测与运行时修正：** 修复 VWAP 与 Keltner ATR 的计算边界；补充策略信号、输入身份与快照校验；合并后的目标仓位保留每条信号的策略身份、贡献数量、优先级和原样 confidence 诊断值，并兼容旧序列化数据；改进订单恢复索引及 PostgreSQL EventLog 尾部读取；Bitget OCO 的双腿成交和子单身份缺失会保留人工对账状态并给出诊断。
- **发布一致性：** tag 工作流固定来源提交，先逐文件比较 Release 草稿与即将上传的 wheel，再从 PyPI 官方文件地址回读三平台 wheel 核对字节；回读证据加入 Release 并刷新 SHA-256 清单。相同 tag 重跑只在 PyPI 已有三份完全一致文件时继续，缺文件或字节冲突都会阻止公开 Release。

## 合并状态记录（2026-12-02，PR #111 合并后）

PR [#104](https://github.com/coeasy/qianxing/pull/104) 至 [#109](https://github.com/coeasy/qianxing/pull/109) 及代码 PR [#111](https://github.com/coeasy/qianxing/pull/111) 已合并到 `main`；本记录以 PR #111 合并提交 `5b6c5f7be6342b3e93f91b811336598dbf11188e` 为代码基线，PR #110 是本次审计文档更新。PR #108 CI [run #46686502933](https://github.com/coeasy/qianxing/actions/runs/46686502933) 的 43/43 检查通过，OKX、Bitget、Binance Spot 公共行情验收 [run #46686503671](https://github.com/coeasy/qianxing/actions/runs/46686503671) 的 3/3 检查通过。PR #109 本地 Console 合同检查 35/35 通过、公共行情验收 [run #46699150604](https://github.com/coeasy/qianxing/actions/runs/46699150604) 成功；其 main CI [run #46705162258](https://github.com/coeasy/qianxing/actions/runs/46705162258) 为 37/39 项成功、无代码失败，macOS Python 3.11 和 3.13 消费检查因未获 runner 而取消。PR #111 CI [run #46710598959](https://github.com/coeasy/qianxing/actions/runs/46710598959) 最终为 38/39 项成功；唯一未完成项是 macOS Python 3.12 wheel 消费检查，两次重跑均排队 15 分钟后在零步骤处取消，runner 未分配。其余 macOS wheel 构建及 Python 版本、Windows/Linux wheel 消费、Rust 与 Paper 合同均通过；性能门禁第一次报告 64 条 Ledger 微基准的单项波动，同机配对复测通过且未发现超阈回归。PR #111 合并后主线 CI [run #46731658303](https://github.com/coeasy/qianxing/actions/runs/46731658303) 已启动，记录时尚未结束。Binance testnet 凭据型步骤因未配置凭据而跳过，不计作 testnet 通过。

### 2026-12-02 · Python SDK 独立消费者验收

PR [#113](https://github.com/coeasy/qianxing/pull/113) 已合入 `main`，提交 `c611190f1f36c3d99ef01b7a88390b6d44e0bc20`。新增的独立 Python SDK quickstart 只使用已安装的 `qianxing` wheel 和随示例提供的 70 根教学 Bar；从源码树外完成数据校验、回测预检、SMA 回测及产物复核。CI [run #46862388551](https://github.com/coeasy/qianxing/actions/runs/46862388551) 39/39 全通过，Python 3.10–3.13 与 Windows/macOS/Linux 组合的 quickstart 均通过；公共行情验收 [run #46862388586](https://github.com/coeasy/qianxing/actions/runs/46862388586) 4/4 通过。该样例不访问交易所、不代表真实历史行情。截至这条阶段记录，v0.4.3 尚未创建 tag 或发布安装包；最终状态见文末。

### 2026-12-02 · Python 内置策略首跑与命令集成

Python wheel 的 `qianxing strategy list/init/backtest` 复用 wheel 内的同版本 `qx-cli`，版本、平台或 schema 不匹配时失败关闭；`qianxing quickstart --profile builtin --strategy macd` 一条命令完成本地样例回测、HTML 报告和 EvidenceBundle 校验。快速首跑默认 MACD，可显式改用其他单标的内置策略；返回结构化运行身份、数据来源和报告路径。新增 6 项策略命令桥接测试、3 项 built-in quickstart 测试；`test_project_runs.py` 71 项全过（2 项因 Windows 符号链接权限跳过）。在这条阶段记录时尚无对应 hosted CI 检查记录；后续跨平台验收见 PR #121。

### 2026-12-03 · wheel 内置策略真实 CLI 验收

clean-install wheel 消费检查现直接执行已安装 `qianxing quickstart --profile builtin`，验证随 wheel 打包的 Rust CLI、HTML 报告、EvidenceBundle、运行身份及不联网/不取凭据/不下单标记。该检查加入 Linux、macOS、Windows 的 Python 3.12 消费矩阵；Actions run #46939398010 的架构 shard 0/4 因重复子进程启动代码失败，随后该次运行被取消，因此这次运行不计为 wheel 消费通过。后续成功结果见 PR #121。

### 2026-12-03 · wheel smoke 架构门禁修复

将 sample 与 builtin wheel quickstart 收敛到同一子进程执行器，避免重复维护环境准备、超时、失败诊断和 JSON 结果解析。针对 Actions run #46939398010 的架构 shard 0/4，本机复跑同一命令得到 427/427 通过；该 run 对应旧代码且已取消，修复后的跨平台 clean-install 消费仍需新的 hosted CI 结果确认。

### 2026-12-03 · PR #121 hosted CI 完成

PR [#121](https://github.com/coeasy/qianxing/pull/121) 已 squash 合并为 `09b55d3`。CI [run #46941008673](https://github.com/coeasy/qianxing/actions/runs/46941008673) 的 39/39 个 job 全部通过、无失败；Python wheel 消费矩阵覆盖 Linux/macOS/Windows 与 Python 3.10–3.13，三个平台的 wheel 构建 smoke 和 Python 3.12 clean-install quickstart 均通过。此 CI 的 Binance testnet 真实凭据步骤因未配置凭据而跳过，不计作 testnet 通过。该阶段完成时，候选尚未创建 tag；最终发布记录见文末。

### 2026-12-03 · PR #123 Python 多账户 HTML 报告

PR [#123](https://github.com/coeasy/qianxing/pull/123) 已合并到 `main`，当时主线提交为 `dcfa6a5e`。新增的 Python 报告入口先调用 Rust 多账户报告核验，再生成离线 HTML；账户数、每账户权益/成交样本及内嵌载荷均有上限，写文件使用原子替换并拒绝覆盖批次产物。报告按账户保持现金、持仓和风险隔离，不对缺少的成交方向或跨币种汇总作推断。主线 CI [run #47007550747](https://github.com/coeasy/qianxing/actions/runs/47007550747) 的 30/30 个 job 全部通过，包含三平台 wheel 构建、Python wheel 消费、PostgreSQL、C++ SDK 和 crates.io SDK quickstart。该次 Binance testnet 凭据步骤未运行，性能工作负载测量因本次提交未触及登记的测量输入而跳过；两者均不计作通过证据。候选和 tag 状态随后变更，最终渠道发布见文末。

这些改进纳入 v0.4.3 候选范围。在候选验收阶段，tag 级跨渠道资产对齐、PyPI 文件回读和 crates.io clean consumer 仍待发行门禁完成；真实私有账户连接和授权 testnet 下单明确不属于本版门禁，未运行的凭据步骤不得算作通过。

## 必须通过的候选验收

1. PR CI、回测与 Paper 验收在同一候选提交通过；安装包的 CLI、原生扩展、Python 元数据、Rust crate、C++ SDK 和冻结版本一致。
2. Windows、Linux、macOS 构建与 clean-install 通过；Rust SDK 14-crate closure 可从 crates.io 干净消费；Python wheel 内 CLI 的 build commit 等于不可变 release tag。
3. OKX、Bitget 和 Binance Spot 公共行情验收通过，报告包含数据来源、窗口、数据质量和结果身份。HTTP 451 或其他地区拒绝必须如实记为受限，不得绕过端点或计作成功。
4. PyPI 发布前比较 Release 草稿附件与待上传构件，发布后从 `files.pythonhosted.org` 下载并比较三平台 wheel 的文件名、字节数与 SHA-256；回读记录加入 Release 并更新清单，任何缺失或差异都不得公开 GitHub Release。
5. 保存 SHA-256 清单、SBOM、release identity 和 provenance；Rust crate 依赖闭包逐包校验 registry checksum 和独立 consumer quickstart。

## 明确不在本候选范围

- 真实交易所私有账户连接、testnet 下单或 production 下单批准。
- 连接器订单类型、杠杆和持仓模式的全量 sandbox conformance。
- 将未测量的九个性能 profile 宣称为达标，或将 Paper 成交描述为交易所撮合结果。

候选验证失败、缺少测试网凭据或外部市场不可达时，保持对应成熟度为未验收；不以源码存在或公开行情成功替代证据。

## 正式发布记录

- GitHub tag `v0.4.3` 指向主线提交 `dee1140a2f7e550c4e277ae8819bd2798d1c5d6b`。正式 Release：[牵星 v0.4.3](https://github.com/coeasy/qianxing/releases/tag/v0.4.3)，最终包含 31 个资产及更新后的 `SHA256SUMS`、SBOM、发布身份和 PyPI 回读证据。
- Python：[PyPI `qianxing==0.4.3`](https://pypi.org/project/qianxing/0.4.3/) 发布 3 个平台 wheel，发布工作流完成下载回读与 SHA-256 对照。
- Rust：[crates.io `qx-sdk 0.4.3`](https://crates.io/crates/qx-sdk/0.4.3) 及其 13 个依赖 crate 发布完成，并通过 registry checksum 与独立消费者验证。
- Python/GitHub Release 工作流 run [47039139082](https://github.com/coeasy/qianxing/actions/runs/47039139082) 的构建、发布门禁、PyPI 上传与回读均通过；最后的 GitHub Release 发布步骤因 `gh` 在临时目录内无法推断仓库而失败。已使用本次流程生成的 PyPI 回读文件补齐 Release 资产与 SHA-256 清单，并核实 Release 已公开。Rust 发布工作流 run [47039225999](https://github.com/coeasy/qianxing/actions/runs/47039225999) 成功。
- Binance testnet 私有凭据步骤因未提供凭据而未运行；真实私有账户、testnet 下单和 production 下单仍不属于本版本的验收结论。公共行情通过不能替代这些验证。
- 后续版本的 GitHub Release 工作流已改为所有 `gh release` 命令显式指定 `--repo "$GITHUB_REPOSITORY"`，避免依赖 runner 当前目录推断仓库。
