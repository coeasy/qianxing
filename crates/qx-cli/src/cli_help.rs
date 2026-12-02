//! CLI 帮助文本：打印的入口集合必须与 `cli.rs` 实际派发的命令名等价。
//!
//! `tools/check_architecture.py` 按"两空格缩进行的首个 token"取本文件打印的入口集合，
//! 与 `cli.rs` 里 `mode` 比较到的命令名做集合相等校验（V10 §7.2 新增不变量）：
//! 帮助里出现派发不了的入口、或存在不写进帮助的能力，都判红。
//! 约定：每条入口独占一行，行内不使用英文逗号，说明行缩进六空格。

use qx_strategy::builtin_signal::MACD_WINDOWS;
use qx_strategy::BuiltinStrategyKind;

use crate::cli_args::{BacktestCommand, Command};

/// 每条命令输出前的统一横幅。
///
/// V12 R4-e 从 `cli.rs` 搬进来：横幅与帮助同属"打印给人看的入口口径"，放在这里更名副其实。
pub(crate) fn print_banner() {
    println!("牵星 Qianxing — 分级校准，量天定位\n");
}

impl Command {
    /// V12 R4-e：`backtest <子命令>` 的输入只来自子命令自己那套位置参数，外层再写的
    /// `[runtime] [frame] [spec]` 在那条链上没有任何落点。此前的行为是照跑不误、把外层
    /// 三个值静默丢掉——用户以为换的是自己那份运行时配置与行情帧，实际跑的是另一份输入。
    /// 现在整轮拒绝，并把两种正确写法点名给他。
    ///
    /// 在此就地退出而不返回 `Result`：这是用法错误，与 `fail_usage` 同一形状；派发处的
    /// `match action` 没有返回值通道，为它重排五条臂不划算。
    pub(crate) fn reject_shadowed_backtest_inputs(&self) {
        let Self::Backtest {
            runtime,
            frame,
            spec,
            action,
        } = self
        else {
            return;
        };
        let Some(action) = action else { return };
        let paths = [runtime.as_deref(), frame.as_deref(), spec.as_deref()];
        let shadowed: Vec<String> = paths
            .into_iter()
            .flatten()
            .map(|path| path.display().to_string())
            .collect();
        if shadowed.is_empty() {
            return;
        }
        eprintln!(
            "backtest {} 的输入只来自它自己的位置参数，外层 {} 不会参与计算；\
             请删掉外层参数，或改用不带子命令的统一回测入口 backtest [runtime] [frame] [spec]",
            action.cli_name(),
            shadowed.join(" / ")
        );
        std::process::exit(2);
    }
}

impl BacktestCommand {
    /// 子命令在命令行里的写法，与 `cli_args.rs` 里 `#[command(name = ...)]` 逐字一致。
    fn cli_name(&self) -> &'static str {
        match self {
            Self::Builtin { .. } => "builtin",
            Self::MultiBuiltin { .. } => "multi-builtin",
            Self::CcxtBuiltin { .. } => "ccxt-builtin",
            Self::Book { .. } => "book",
        }
    }
}

pub(crate) fn print_cli_help() {
    println!(
        r#"牵星 Qianxing CLI

配置与运维入口：
  init [runtime.json] [--force]
      创建本地运行时配置及可复用的样例数据/调度文件。
  init [runtime.json] --profile <base|builtin|paper|ccxt|ashare|multi-venue|backtest|research-local|crypto-paper|crypto-sandbox-acceptance> [--force]
      按场景创建自包含项目；会自动改写 deploy/ 样例路径并复制依赖文件。
  init [runtime.json] --strategy <name> [--force]
      创建绑定内置策略和样例 BarFrame 的可直接回测项目。
  quickstart [项目目录] [--strategy <name>] [--profile <builtin|ashare|ccxt|paper|multi-venue>] [--exchange okx|binance|bitget] [--market-type swap|spot] [--days N] [--timeframe TF] [--as-of-ms UTC_MS] [--html] [--force] [--json-result]
      默认一条命令跑完首跑链条：建内置策略项目 → doctor → backtest → report → status；
      --json-result 在成功时追加 schema_version=1 的 [QuickstartResult] JSON 行，包含运行、报告、证据包路径和复核状态，适用于脚本与 SDK 集成。
      --strategy 可选 sma_cross、ema_cross、macd、rsi、bollinger、donchian_breakout、momentum、mean_reversion、grid、atr_trend、keltner_trend、vwap_reversion 或 volatility_breakout；
      --profile ccxt 默认使用 OKX BTC 永续合约最近 30 天 1h 真实公开行情；--exchange 切换 OKX/Binance/Bitget 时自动选择对应 BTC 永续合约，--market-type spot 目前仅启用 Binance BTC/USDT 现货公共行情；--instrument 可显式覆盖；--days/--timeframe 调整窗口；--as-of-ms 固定窗口上限以复现同一结束 K 线；只读，不加载密钥或提交订单。
      --profile paper 在新目录运行 Scheduler → Strategy → 本地 Paper Execution → Ledger；报价为本地合成 L1，不联网、不读取密钥、不提交实盘订单，且不支持 --force。
      --profile paper 使用独立的四步 Paper 链，不生成历史回测报告；已有目录、--html、--strategy 和 --force 都会在写入前拒绝。
      --profile multi-venue 使用项目内双腿 BarFrame 与冻结市场规格，一条命令完成 cross_venue_arbitrage 回测、组合报告与证据核验；离线运行，不连接交易所、不读取密钥、不提交订单。
      CCXT 专属参数只能与 --profile ccxt 组合；最多 365 天、100000 根 Bar，月份周期不支持。
      --html 可额外生成自包含 HTML 报告与 SVG 图表；只写指定目录，任一步失败只回显那一步的命令原文并以 2 退出。
  guide [researcher|strategy-author|operator|integrator] [--json]
      按角色打印可复制的上手步骤；--json 输出 schema_version=1 的机器可读指南，不传角色时包含四条路径。
  doctor [runtime.json] [--json]
      一次检查配置、路径、策略输入和"这份配置能否构建出运行时监督器"；不启动 worker，
      因此不判运行健康，也不连接交易所、不发送订单。
  doctor --capabilities [--json]
      离线查看统一产品能力矩阵；用 --capability-id <ID> 查看支持限制与验收证据。
      用 --operation balance.read|orders.read|positions.read|cashflows.read|funding.read|account_settings.read 查询私有读取范围。
      静态登记不代表当前环境连通、凭据可用或沙盒验收通过。
  config explain [runtime.json] [--json]
      输出有效配置摘要或机器可读配置；只显示凭据引用，不显示密钥内容。
  config validate [runtime.json]
      校验配置和所有已配置的本地文件引用。
  config fingerprint [runtime.json]
      输出不含 config_fingerprint 字段自身的稳定配置指纹。
  config lock <runtime.json> [output.json] [--force]
      生成带发布指纹锁的配置副本，不读取或输出密钥内容。
  run <子命令> [参数...]
      统一执行常用安全入口；paper 只运行本地 Paper 验收，不发送真实订单。
  status [runtime.json] [--json]
      查看本地运行配置、Worker、回测结果和安全状态；不连接交易所。
  report [runtime.json|summary.json|run.multi-market-depth.json] [--json] [--html] [--evidence] [--against SUMMARY]... [--benchmark-bars BAR_FRAME] [--benchmark-calendar JSON] [--benchmark-csv PATH] [--strategy-diagnostics JSON] [--xlsx PATH] [-o|--output PATH]
      查看最新或指定回测报告；--json 输出可供脚本消费的完整摘要。
      --html 写出 <stem>.report.html 与三张 SVG；-o/--output 可改输出前缀，需与 --html 同用。
      --against 可重复指定其他 summary，生成同标的、同数据指纹的横向指标排名；与 --html 同用时输出离线对照表。
      --benchmark-bars 输入基准 BarFrame，要求与权益曲线时间戳逐项精确对齐；按原始未复权 close 计算每 Bar 相对指标，不年化；可与 --evidence 同用并纳入可搬运证据包，也可与 --against 同用为每轮比较结果绑定同一基准。
      --benchmark-calendar 可选传入带来源与 calendar_id 的 A 股交易日历；严格验证基准/组合日线覆盖日历范围内每个交易日，拒绝缺日、非交易日或日内多条记录。
      --benchmark-csv 与 --benchmark-bars 同用时，导出逐 Bar 组合/基准收益序列及主动收益 CSV；结合 --against 时合并输出各轮序列并附 run_id。
      --strategy-diagnostics 绑定诊断 JSON；核对策略、标的与数据身份，可导出到 HTML、JSON、XLSX；与 --evidence 同用时进入单次 Bar/多市场 Bar/多市场深度证据包。
      --xlsx 导出 Excel 工作簿；单轮报告含摘要、权益/持仓、成交、月度收益及可选基准序列，同输入对照另含排序与指标明细。
      多市场 Bar/深度报告可将已预计算诊断绑定到 HTML/JSON/XLSX 报告并筛选查看；XLSX 包含诊断摘要和可分段还原的完整 JSON。多市场 Bar 与深度 --against 的 --strategy-diagnostics 分别使用 schemas/multi-market-bar-diagnostic-comparison-v1.json 和 schemas/multi-market-depth-diagnostic-comparison-v1.json，按 run_id 为每次运行提供诊断数组；报告会重开摘要并重验输入身份。
      单次 Bar、多市场 Bar 与多市场深度可将诊断附件随 EvidenceBundle 导出并离线校验；该校验验证文件摘要和身份，不重算诊断。多市场深度运行摘要可导出逐市场质量 HTML/XLSX；--against 接受相同市场顺序和数据指纹的深度运行，输出排序和可筛选诊断对照。
      --evidence 在复核链通过后再聚一份 <stem>.evidence.json（EvidenceBundle，generation=run）：把 RunManifest
      身份、四份产物指针、数据身份、配置与策略身份、模型假设、构建身份、验证级别、未验证清单与
      离线复算指引收进同一份文档，供「同一运行由 RunManifest 离线复算」用；只聚合不重算指标。
      报告含指标卡、内嵌图与产物身份表，无外链、可离线打开；未连接真实交易所。
  evidence sign <venue.evidence.json> --signing-key-file <seed.hex> --signature-file <signature.json>
      使用文件中的 32 字节 Ed25519 种子为 L3/L4 venue EvidenceBundle 签名；私钥不写入产物。
  evidence verify <venue.evidence.json> --signature-file <signature.json> --trusted-key-file <public.hex>
      离线核验签名与规范化证据内容；可信公钥由调用方独立提供。签名不替代真实 venue 事实核验。
  evidence verify-run <run.evidence.json> [--recompute]
      核验文件摘要、RunManifest 身份与输入指纹；--recompute 支持 Bar 策略、单标的 L1/L2 深度、双腿 multi-builtin 与多市场 Bar，
      要求匹配代码版本，并逐字段核对重跑得到的 RunManifest。
  evidence pack-multi-market-run <run.multi-market.json>
      从已完成的多市场 Bar 回测产物、RunManifest、权益/成交副件与各市场输入生成 run EvidenceBundle。
  evidence pack-multi-account-run <multi-account-result.json> --spec <multi-account-spec.json> --output-dir <DIR>
      先对每个成功账户执行 report --evidence，再将批次结果、规格及所有账户便携 EvidenceBundle 原子打包。
  evidence verify-multi-account-run <DIR> [--recompute]
  evidence pack-multi-account-joint-run <multi-account-joint-result.json> --spec <multi-account-joint-spec.json> --output-dir <DIR>
  evidence verify-multi-account-joint-run <DIR> [--recompute]
      离线验真批次规格/结果身份、全部账户 EvidenceBundle、输入指纹与账户归属；--recompute 会在隔离目录独立重跑整个批次。
  evidence pack-multi-account-depth-run <multi-account-depth-result.json> --spec <multi-account-depth-spec.json> --output-dir <DIR>
      将多账户 Tick/OrderBook 批次结果、规格与每个成功账户的便携 EvidenceBundle 原子打包。
  evidence verify-multi-account-depth-run <DIR> [--recompute]
      离线验真多账户深度输入与账户归属；--recompute 会在隔离目录独立重跑整个批次。
  evidence recompute-experiment <experiment.json>
      在匹配代码构建上复算单市场 Bar 参数网格的全部候选，并验证原始与重跑产物。
  evidence recompute-depth-experiment <depth-experiment.json>
      在匹配代码构建上复算单市场 Tick/OrderBook 参数网格的全部候选，并验证原始与重跑产物。
  evidence recompute-multi-market-experiment <experiment.multi-market-experiment.json>
      在匹配代码构建上复算 Bar 参数网格中的全部候选，并逐项比较结果与 RunManifest。
  evidence recompute-multi-market-depth-experiment <experiment.multi-market-depth-experiment.json>
      在匹配代码构建上复算深度参数网格中的全部候选，并逐项比较结果与 RunManifest。
  evidence recompute-multi-leg-experiment <experiment.multi-leg-experiment.json>
      在匹配代码构建上复算多腿参数网格中的全部候选，重放共享事件流并比较双腿归因结果。
  evidence pack-multi-leg-experiment <experiment.multi-leg-experiment.json> --output-dir <DIR>
      将完整多腿实验报告、原始规格、双腿输入及候选归因产物封装为独立目录，并记录逐文件 SHA-256。
  evidence verify-multi-leg-experiment <DIR> [--recompute]
      核验实验包的文件清单与身份；--recompute 在匹配代码构建上从包内输入重跑完整候选网格。
  evidence pack-multi-market-experiment <experiment.multi-market-experiment.json> --output-dir <DIR>
        将多市场 Bar 实验报告、原始规格、市场输入和候选运行产物封装为可搬运目录。
  evidence pack-multi-market-depth-experiment <experiment.multi-market-depth-experiment.json> --output-dir <DIR>
        将多市场深度实验报告、原始规格、市场输入和候选运行产物封装为可搬运目录。
  evidence verify-multi-market-experiment <DIR> [--recompute]
        核验多市场 Bar/depth 实验包文件与身份；--recompute 从包内输入重跑完整候选网格。
  evidence export-run <run.evidence.json> --output-dir <DIR> [--runtime-config <PATH>] [--market-spec <PATH>] [--build-attestation <PATH>]
      将运行证据、工件和输入数据复制到可搬运目录；双腿回测会分别复制 primary/reference 输入；可附带运行时配置及引用文件，并校验/搬运第三方策略构建材料。
      深度回测的配置摘要不是 RuntimeConfig 指纹；是否匹配由离线 RunManifest 复算确认。导出后如需签名，应签新 evidence.json。
  live-check [production.runtime.json] [--json]
      执行实盘启动前静态门禁，不连接交易所、不发送订单。
  runtime-check [runtime.json] [--json]
      校验运行时拓扑并输出健康与配置指纹。
  storage-adopt-postgres --schema <名称> [--dsn-env <环境变量名>]
      显式认领与仓库已知迁移完全匹配的无台账 PostgreSQL schema；默认从 QX_POSTGRES_DSN 读取连接串。

策略与回测入口（撮合内核统一为 qx-xingban）：
  strategy list [--json]
      列出内置策略，以及各自被哪个回测入口接受、信号读哪几个参数（同 builtin-strategies）；--json 输出 schema_version=1。
  strategy init <strategy> [runtime.json] [bar-frame.json] [--signal-knob NAME=INTEGER]... [--json] [--force]
      从模板生成可直接回测的内置策略配置；--json 输出配置/行情路径与下一步命令，信号参数错误会拒绝。
  strategy backtest <runtime.json> <bar-frame.json> [market-spec.json] [--dataset-manifest <manifest-v2.json>]
      使用统一回测引擎运行策略并保存结果产物。strategy.builtin_* 信号参数在这里生效，
      并印进 [Strategy · Signal] 行；同一份配置在 backtest builtin 上必须给出同一套信号。
      可选数据质量清单须由 data-validate 针对同一文件生成，dataset-id/version 分别为
      strategy-bars:<instrument> 与 barframe-json-v1；运行前会核对内容 SHA-256 和数据身份。
  strategy diagnose-depth <run.multi-market-depth.json> --output <diagnostics.json> [--html]
      复验深度输入、质量清单和 RunManifest 后，从 Rust 内置策略配置生成多标的预热窗口与历史轨迹诊断。
      --html 会继续复核并生成交互式 HTML 研究报告。外部策略和动态账户 sizing 暂不支持自动重建；
      未来扰动明确标注为未执行，供应商 PIT 可见性标记未知。
  strategy diagnose-multi-bar <run.multi-market.json> --output <diagnostics.json> [--html]
      复验多市场 Bar 输入、质量清单和 RunManifest 后，为全部 Rust 内置策略槽生成未来扰动、预热轨迹与 PIT 可见性诊断。
      --html 会把诊断接入交互式研究报告；外部策略和动态账户 sizing 失败关闭，并受总 Bar 数和重放预算限制。
  strategy diagnose-multi-account <multi-account-result.json> --spec <multi-account-spec.json> --output <diagnostics.json> [--html]
      按账户身份重验并为成功的 Rust 内置 Bar 策略生成未来扰动、预热轨迹与 PIT 可见性诊断；失败账户不生成诊断。
      所有成功账户诊断会合并成可复核附件，最多 32 个账户、累计 262,144 根 Bar、1 MiB 输出；--html 接入多账户交互报告。
  strategy diagnose-bar <run.summary.json> --spec <backtest-spec.json> --output <diagnostics.json> [--html]
      复验摘要、RunManifest、完整规格和 BarFrame 指纹，再重建 Rust 内置策略，生成未来扰动、预热窗口/轨迹与 PIT 可见性诊断。
      --html 会把诊断接入现有交互式回测研究报告；动态账户 sizing 与多策略组合明确拒绝自动重建。
  backtest [runtime.json] [bar-frame.json] [market-spec.json]
      使用统一 Rust 撮合引擎运行跨语言策略回测。
  backtest builtin <strategy> <bar-frame.json> [market-spec.json] [quantity] [--config <runtime.json>]
      使用内置策略和统一 Rust 撮合引擎回测。
      --config 读取的是策略口径（风控规则、撮合模型、成本规则、market spec 与 A 股段），
      可选 strategy.max_bar_volume_participation_bps 会限制每根 Bar 上所有订单的累计成交量占比；
      配置范围为 1..=10000，缺省不启用，剩余挂单延至后续 Bar。该 OHLCV 容量约束不声称重建盘口/队列，
      实际模型与比例写入 summary 的 FillModel 描述子。
      以及 strategy.builtin_fast_window / builtin_slow_window / builtin_period /
      builtin_threshold_bps 这四个信号参数：逐项可省，写了就必须生效并在 stdout 印出 [· Signal] 行，
      非法取值整轮失败。四个键按 kind 分成子集，子集外的键不会偷偷改结果（MACD 的 12/26/9 是
      内核常数，四旋钮一个都不读）：生效的那几项印在 knobs 格，提了却没上场的键名印在
      declared_unused 格，摘要里同样落这两格。每个 kind 读哪几项由 builtin-strategies 第四列给出。
      下单数量仍由命令行 quantity 点名；配了 A 股快照就必须生效，快照非法即整轮失败。
  backtest multi-builtin <strategy> <primary-bar.json> <reference-bar.json> [primary-spec.json] [reference-spec.json] [quantity] [--funding-bps <n>] [--quantity <n>] [--root <产物目录>] [--config <runtime.json>] [--primary-dataset-manifest <清单>] [--reference-dataset-manifest <清单>]
      对齐两条 BarFrame，使用同一信号驱动双腿独立账户回测，并按 SpreadOrderGroup 汇总组级费用/保证金/资金费归因。
      保证金与资金费只向 market spec 声明为衍生品的腿计提；--funding-bps 非零时两条腿都必须带 spec，缺失一律先拒再跑。
      --config 的 A 股段（strategy.ashare_rules_path 等）在这里没有落点：一份策略段套不住两条腿各自的交易制度，配置了即整轮拒绝。
      strategy.builtin_* 信号参数在本链生效（两条腿共用同一份信号），生效口径印进 [Multi · Signal] 行。
      --root 会持久化两份腿级摘要/RunManifest/权益与成交 CSV、组合摘要与 EvidenceBundle；可用 report 导出 JSON/HTML/XLSX，并在同一组腿数据上比较不同运行。
      质量清单须成对提供；回测前逐腿核对源文件摘要、数据身份和质量字段，结果报告保留两腿各自的清单身份。
  backtest ccxt-builtin <ccxt-config> <strategy> <instrument> <start_ms> <end_ms> [timeframe] [market-spec.json] [quantity] [--target-notional <QUOTE_AMOUNT>] [--config <runtime.json>] [--use-public-default-fees]
      一次完成 CCXT OHLCV 获取、不可变 BarFrame 快照与 DatasetManifestV2 绑定、持久内置策略回测。
      交易所/交易对/timeframe/请求窗口写入来源 lineage，内容变化形成新数据身份；A 股段与费用口径同样生效。
      --use-public-default-fees 使用 market metadata 的公开默认 maker/taker 费率；需两者均存在且可精确换算为整数 bp，账户自定义费率请用 runtime cost_rules_path。
  backtest book --fill-tier <l1|l2> --root <产物目录> <strategy> <depth-frame.json> [market-spec.json] [quantity] [--fee-bps <n>] [--latency-snapshots <n>] [--market-impact-bps <n>] [--config <runtime.json>] [--dataset-manifest <manifest-v2.json>]
      深度档回测：--fill-tier 只认 l1 与 l2 两个值。l1 走 Tick 内核，帧里每一 snapshot 必须只有一档
      盘口（多一档即拒）；l2 走订单簿内核，按内核的 L2L3 档位吃掉帧里带的全部深度，因此没有第三个
      l3 旗标——更深档位不是另一个参数，而是 depth frame 里那些档；产物会写明实际使用的撮合内核。
      可用 data-validate-depth 生成质量清单，回测时核对源文件 SHA-256、标的、档位、时间范围及重算缺口。
      --fee-bps 优先级：显式旗标 > 运行时配置 cost_rules_path 的 taker_bp > 内核默认吃单费率。
      成本规则里的延迟设置在深度档没有落点，非零会直接报错而不是被忽略。
      --config 的 A 股段同理：盘口引擎没有 T+1、整手与涨跌停的挂钩点，配置了即整轮拒绝。
      strategy.fill_model 在这条链同样没有落点——深度档的撮合口径就是上面那三个参数，配了即整轮拒绝。
      strategy.builtin_* 信号参数在本链生效，生效口径印进 [Depth · Signal] 行。
      --latency-snapshots/--market-impact-bps 是深度撮合模型参数，缺省全 0 即逐档吃单；
      两者都会写进执行描述符与产物摘要，换参数就是换结果口径。内核的队列前置参数只作用于
      限价单，而内置策略一律发市价单，因此没有做成旗标。
  builtin-strategies [--json]
      列出 17 个内置策略及各自被哪个回测入口接受：13 个单标的策略可走 builtin / ccxt-builtin /
      book，4 个套利 kind 只被 multi-builtin 接受（book 会明确拒绝它们）。第四列写明该 kind 的
      信号真正读哪几个参数，清单外的 strategy.builtin_* 键不会改结果（none 表示四项都不读）。--json
      输出 versioned JSON，提供名称、说明、回测入口、是否需要第二条行情和有效信号参数列表。
  fast-backtest <manifest.json>
      并行执行多个独立回测任务，适合多标的、多币种和多参数批量验证；每个 job 可选填 dataset_manifest，
      与 strategy backtest 一样复核数据身份、源文件摘要和质量报告。
  dataset-ingest <bar-frame.json> <dataset-id> <version> <data-dir>
      将标准化 BarFrame 增量合并到单机数据集缓存并注册 DatasetManifest。可追加
      --snapshot-context <context.json> --timezone <tz>，把合并后的完整 BarFrame、v2 manifest
      与 owner context 校验后幂等发布 DatasetSnapshotV1；同身份内容漂移会被拒绝。
  dataset-bundle <bundle.json> <data-dir> [bar-frame.json] [--snapshot <DatasetSnapshotV1.json>]
        校验并持久化 DatasetBundleManifest；含 bars 的 bundle 必须提供 BarFrame 与 DatasetSnapshotV1，核对精确字节、清单指纹和缺口。
        bars snapshot 纳入 bundle fingerprint，并在策略回测时与实际 BarFrame 重核；无 snapshot 的旧 bundle 不具备执行资格。
  data-validate <bar-frame.json> <dataset-id> <version> <interval-ms> <output.json> [--timezone <tz>] [--json]
      只读诊断一份 BarFrame 的连续性（乱序/重复/缺口）并落一份 DatasetManifestV2，不改动源文件。
  data-validate-depth <depth-frame.json> --tier <l1|l2> <interval-ms> <output.json> [--timezone <tz>]
      诊断 L1/L2 深度帧的采样间隔并落 DatasetManifestV2；depth frame 文件保持只读。
      清单会记录 interval_ms，后续回测可据此独立复算 missing_intervals。
      output 已存在时改为复核：逐字段一致即通过，数据变了或不是清单文件当场拒绝（同一身份不容两种内容）。
      --timezone 缺省 UTC；--json 把清单正文一并打到标准输出。
  data-snapshot <data.json> <manifest.json> <context.json> <snapshot.json>
      用 DatasetSnapshotContextV1 将 instrument role、采集语义、交易日历、精度/单位及公司行为口径绑定到清单；
      发布前复核原始数据 SHA-256，output 只接受幂等相同内容。
  app <validate-dataset|preflight-backtest|backtest|verify> <spec.json>
      应用层用例入口（T2-2）：三条入口分别调 qx-app 的 validate_dataset / run_backtest / verify_run。
      validate-dataset <DatasetSpec.json>  校验一份数据集能否支撑 Bar 回测；数据不足是裁决不是错误。
      preflight-backtest <BacktestSpec.json>  只读检查数据、策略预热、显式成本输入与规则覆盖，不创建产物。
      backtest <BacktestSpec.json>         跑一次 Bar 回测，落 <run_id>.run.json / .summary.json 与 .equity.csv / .fills.csv。
      verify <BacktestOutcome.json>        复核那四份产物，输入取 `app backtest` 的 stdout。
      成功时 stdout 只有一份 JSON；失败时 stderr 给出同一份 AppError JSON，与 Python/HTTP 两个入口
      逐字节可比（同一 use case、同一错误 code 与 correlation id）。这条链是同步 Bar 切片，不含
      market spec、A 股制度与跨语言策略——那些能力在 backtest builtin 上，两者互不替代。
  plan <kind> <file> [--json|--template]
      按类型名读入并校验一份地基规格对象，印出身份、规格版本与稳定指纹；
      kind 取 project / dataset / experiment / run-record / run-evidence / capability / evidence / schema-registry / canonical-run-spec。
      --json 改印规范化正文；experiment / capability / schema-registry 支持 --template 写入占位模板，拒绝覆盖已有文件。
      证据对象必须由真实运行或验收生成，不提供占位证据；缺版本号或字段越界当场拒绝并以 2 退出，告警走 stderr。
  ccxt-market-spec <ccxt-config.json> <instrument> <output.json>
      拉取并冻结 CCXT 市场规格；同时按交易产品写入标的角色，供实盘角色门禁校验（需要 CCXT worker 依赖）。

运行时与服务入口：
  serve [runtime.json]
      启动 qx-api HTTP 服务，只读查询与受权限约束的控制命令。
      它受理的 SubmitOrder 会写进与执行 worker 同一条队列，因此这里也当场拒绝
      strategy.ashare_rules_path：订单形状在入队前就定死了，A 股段改变不了它（V12 R1）。
  console [runtime.json] [--init <path>] [--generate-token]
          [--public-market-provider <okx|binance|bitget>] [--market-type <spot|swap>]
      在回环地址上启动同源 BFF 控制台：一个源同时发静态控制台资源并代理 API，
      浏览器侧因此不需要 CORS 名单。引导令牌优先从配置点名的环境变量读（不进命令行），
      缺失时临时生成一次性令牌并打印入口 URL；用它换一份 HttpOnly 会话 cookie；
      非 GET 请求还必须带 X-QX-CSRF 且 Origin 与 Host 同源。
      身份由这一层按配置注入，页面不能自声明；没有 api.console 段的配置一律拒绝启动。
      --init <path> 写出一份就绪模板（拒绝覆盖已有文件）；--generate-token 打印令牌和当前 shell 的环境变量赋值。
      显式添加 --public-market-provider 会同时生成公共行情 Provider 与无凭据 CCXT 配置；默认 swap，spot 当前仅支持 Binance。
  supervise [runtime.json] [--allow-unmanaged-roles]
      按配置拉起并监督 worker 子进程。
  scheduler-worker <runtime.json> <worker-id> [--once]
      运行调度 worker；--once 只推进一个 tick。
  strategy-worker <runtime.json> <worker-id> [--once]
      运行策略 worker；信号在 Rust 侧过风控后入队。
      入队的每一笔订单形状已经定死，所以这里同样当场拒绝 strategy.ashare_rules_path（V12 R1）。
  paper-worker <runtime.json> <worker-id> [--once]
      运行 Paper 执行 worker（也承载配置中的 spread_recovery 角色）。
      strategy.ashare_rules_path 在这里会被当场拒绝：提交前的闸门没有 T+1/整手/涨跌停的落点（V11 Q65）。
  binance-worker <runtime.json> <worker-id> [--once]
      运行 Binance 行情/执行/对账 worker。
      执行与补腿角色同样当场拒绝 strategy.ashare_rules_path；行情与对账角色不受影响。
  ccxt-worker <runtime.json> <worker-id> <ccxt-config.json> [--once]
      运行 CCXT 执行 worker。
      执行与补腿角色同样当场拒绝 strategy.ashare_rules_path；行情角色不受影响。
  ccxt-fetch-ohlcv <ccxt-config.json> <instrument> <start_ms> <end_ms> <output.json> [timeframe] [--manifest <file>]
      下载 CCXT OHLCV，冻结 BarFrame 并生成质量清单；默认清单路径为同目录 <output-stem>.manifest.json。
  outbox-relay <data-root> <nats-url> <subject-prefix> [limit]
      把文件 outbox 中的事件转发到 NATS（需 --features nats 构建）。
  outbox-relay-postgres <runtime.json> <nats-url> <subject-prefix> [limit]
      从 PostgreSQL outbox 转发事件到 NATS（需 --features 'nats postgres' 构建）。
  outbox-relay-worker <runtime.json> <worker-id> [--once]
      以配置驱动的 outbox relay worker（需 --features nats 构建）。
  event-consumer-worker <runtime.json> <worker-id> [--once]
      事件消费 worker，带消费位点与死信队列（需 --features nats 构建）。
  consumer-dlq-replay <runtime.json> <group-id> <event-id>
      回放一条进入死信的事件（需 --features nats 构建）。
  recovery-child <queue-root> <action> <owner> <now> [token-or-lease] <command-id>
      供跨进程恢复验收器调用的最小子命令：只操作持久化控制命令队列。
      <now> 与 lease 参数都是 epoch 秒（队列租约域），不是运行时的毫秒墙钟。

实盘与订单入口（会访问交易所）：
  binance-public-probe <testnet|mainnet> [instrument]
      只读探测 Binance 公共接口，不需要凭据。
  binance-private-probe [runtime.json] [worker-id]
      只读探测 Binance 私有接口，需要配置引用的凭据。
  binance-submit-order <runtime.json> <worker-id> <command.json>
      向 Binance 提交一条命令队列中的 SubmitOrder，真实下单。
      配了 strategy.ashare_rules_path 即在任何副作用之前拒绝（V11 Q65）。
  paper-submit-order <runtime.json> <command.json>
      在 Paper venue 上提交一条 SubmitOrder，不访问交易所。
      配了 strategy.ashare_rules_path 即在任何副作用之前拒绝（V11 Q65）。
  ccxt-submit-order <runtime.json> <worker-id> <ccxt-config.json> <command.json>
      经公共 CCXT Worker 提交一条 SubmitOrder（Binance/OKX/Bybit 等由 exchange_id 决定），真实下单。
      CCXT 凭据只经环境变量名引用（写在 ccxt-config.json 的 credential_env），不进命令行/运行时配置。
  paper-e2e [runtime.json] [--quote-price-raw PRICE] [--quote-qty-raw QTY]
      跑一次 Paper 主链路验收（注入合成行情，不接真实 feed）；可用 raw 定点价格覆盖默认 99/100 报价，
      覆盖时 bid 与 ask 相同，数量默认 1000 单位。
  paper-check [runtime.json]
      按 Scheduler → Strategy → Paper Execution → Ledger 验收主体链路；与 paper-e2e 一样注入
      一条固定合成 L1 报价（99/100），不接真实 feed。
      --json 输出共享体检报告与本轮 Paper 执行层结果；当日调度复用既有事实时 P 层为 not_assessed。
  reconcile <runtime.json> [worker-id]
      用运行时配置指向的本地 EventLog 账本与配置内 Binance 账户做真实对账；
      缺少本地或远端来源时按用法错误退出，不再打印演示差异。

自校验与帮助：
  all
      完整自校验：质量门 + 真实 qx-xingban 内核算法回测 + 插件装配 + Paper venue 冒烟。
      --json 输出共享 R/P/O/L 分层报告；仅覆盖合成输入与本地 PaperVenue，不表示运行时或实盘就绪。
  verify
      只校验确定性内核：质量门与同输入同哈希的重放校验。
      --json 输出共享 R/P/O/L 分层报告；P/O/L 不在本命令范围内。
  ecosystem
      因子/协议/数据源/调度/控制面/API 路由的进程内生态冒烟，全部使用合成数据。
      --json 输出共享 R/P/O/L 分层报告；P/O/L 不在本命令范围内。
  paper
      Paper venue 的进程内冒烟，不写入任何账本产物。
  help
      打印本入口摘要；--help 与 -h 是同一条入口的别名。用法错误不再打印它，只回错误正文与下一步。
  version
      打印一行构建身份：版本、git 提交前 7 位、目标三元组与构建档；--version 与 -V 是同一条入口的别名。

使用 `qx-cli help` 查看入口摘要；worker 与下单入口必须显式给出 runtime 配置，完整说明见 README.md 与 deploy/README.md。"#
    );
}

/// 内置策略 kind 的回测准入分区：这 4 个 kind 需要两条对齐的 BarFrame，只有
/// `backtest multi-builtin` 接受；三个单标的入口（`builtin` / `ccxt-builtin` / `book`）必须拒绝。
/// `qx-strategy` 里"缺 `reference_instrument` 即非法"是同一条事实的内核侧表述，两边一致性由
/// `src/tests/backtest_entries.rs` 的行为用例逐 kind 复现（V11 Q0b）。
pub(crate) const MULTI_LEG_KINDS: [BuiltinStrategyKind; 4] = [
    BuiltinStrategyKind::PairsArbitrage,
    BuiltinStrategyKind::BasisArbitrage,
    BuiltinStrategyKind::CrossVenueArbitrage,
    BuiltinStrategyKind::SpotFuturesArbitrage,
];

/// 某个 kind 实际能被哪个回测入口接受 —— `builtin-strategies` 的输出与帮助文本共用这一处，
/// 免得帮助再写成"17 个策略都能用于回测/Paper/策略接入"。
pub(crate) fn backtest_entry_of(kind: BuiltinStrategyKind) -> &'static str {
    if MULTI_LEG_KINDS.contains(&kind) {
        "multi-builtin"
    } else {
        "builtin / ccxt-builtin / book"
    }
}

/// `builtin-strategies --json` 与 `strategy list --json` 共用的 schema v1 机器目录。
pub(crate) fn builtin_strategy_catalog_document() -> serde_json::Value {
    let strategies = BuiltinStrategyKind::ALL
        .into_iter()
        .map(|kind| {
            let backtest_entries = if kind.needs_reference_leg() {
                vec!["multi-builtin"]
            } else {
                vec!["builtin", "ccxt-builtin", "book"]
            };
            serde_json::json!({
                "name": kind.name(),
                "description": kind.description(),
                "backtest_entries": backtest_entries,
                "requires_reference_leg": kind.needs_reference_leg(),
                "signal_knobs": kind.signal_knobs().iter().map(|knob| knob.field()).collect::<Vec<_>>(),
                "signal_parameters": kind.signal_knobs().iter().map(|knob| serde_json::json!({
                    "name": knob.field(),
                    "config_key": knob.config_key(),
                    "default": knob.default_value(),
                    "minimum_inclusive": knob.minimum_value(),
                    "maximum_inclusive": knob.maximum_value(),
                    "unit": knob.unit(),
                    "exclusive_less_than": knob.exclusive_less_than(),
                })).collect::<Vec<_>>(),
                "fixed_signal_parameters": if kind == BuiltinStrategyKind::Macd {
                    serde_json::json!({
                        "fast_window": MACD_WINDOWS.0,
                        "slow_window": MACD_WINDOWS.1,
                        "signal_window": MACD_WINDOWS.2,
                        "unit": "bars",
                    })
                } else {
                    serde_json::json!({})
                },
                "research_guidance": {
                    "family": kind.research_family(),
                    "data_scope": if kind.needs_reference_leg() { "aligned_two_instrument_ohlcv" } else { "single_instrument_ohlcv" },
                    "signal_contract": "target_signal_only; sizing, costs, risk and fills are configured separately",
                    "known_limitations": kind.research_limitations(),
                },
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({"schema_version": 1, "strategies": strategies})
}

/// `builtin-strategies` 与 `strategy list` 的四列输出：名称、说明、真正接受它的回测入口、
/// 它的信号读哪几个 `strategy.builtin_*` 参数；JSON 模式复用同一份 kind 数据。
pub(crate) fn print_builtin_strategies(json: bool) {
    if json {
        match serde_json::to_string(&builtin_strategy_catalog_document()) {
            Ok(serialized) => println!("{serialized}"),
            Err(error) => {
                eprintln!("[qx-cli · CLI] 内置策略目录序列化失败: {error}");
                std::process::exit(2);
            }
        }
        return;
    }
    for kind in BuiltinStrategyKind::ALL {
        println!(
            "{}\t{}\t[{}]\tknobs={}",
            kind.name(),
            kind.description(),
            backtest_entry_of(kind),
            kind.signal_knob_list()
        );
    }
}
