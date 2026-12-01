//! `qx-cli quickstart` 的首跑契约（易用性 P2 第一格 / #260 #261）。
//!
//! 三条判据都来自本轮实测，不是设计愿望：
//! - 一条命令走完六步首跑：退出码 0、六句 `[完成]` 按顺序出现、项目里 18 份
//!   文件，且 `result_hash` 与同一输入的直跑链**逐字相等**。quickstart 直调同一批函数，所以这条
//!   相等性是结构性的——一旦有人把它改成"另起一套实现"，先在这里判红。
//! - #260 屏幕上印出的程序名必须就是这台机器上敲得动的那个：判据取测试二进制自身的文件名，
//!   不在这里再抄一份字面量。`qx-cli version` 那行的 `qianxing …` 是产品身份词，由
//!   `version_and_usage_echo.rs` 钉住，与这里的命令行前缀不是一回事。
//! - #261 指路的三条命令照抄都要退 0：这一格的收尾指路曾是 `paper-check <macd 项目>`，
//!   实测以 2 退出（Paper 主链路缺少启用的 Scheduler worker）。
//!
//! 失败面只钉真实可复现的那一步：不带 `--force` 重跑必然撞在第 1 步，此时回显必须是那一步的
//! 原文命令加重跑整条的写法，并以 2 退出，且一个已有文件都不许动。

use std::path::{Path, PathBuf};
use std::process::Command;

/// `init` 落 11 份（含 Grafana 面板），首轮回测落 6 份（项目清单、datasets manifest、runs 四份核心产物及事件追溯 sidecar），
/// 报告再落 1 份 EvidenceBundle。`src/tests/init_onboarding.rs` 中的 `init_lands_ten_files_and_the_advertised_backtest_adds_six`
/// 逐文件钉住前两项；quickstart 用例钉住新增证据包，改模板时两处口径都要一起更新。
const EXPECTED_PROJECT_FILES: usize = 18;

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("仓库根目录")
        .to_path_buf()
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_qx-cli"))
}

/// #260 的判据口径：这台机器上真正敲得动的那个名字。
fn program() -> String {
    binary()
        .file_stem()
        .expect("测试二进制有文件名")
        .to_string_lossy()
        .into_owned()
}

/// 临时目录按用例名与进程号取：集成用例并行跑，共用一个目录会互相踩产物。
fn temp_base(label: &str) -> PathBuf {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("仓库根目录")
        .join("target/qx-cli-test-tmp")
        .join(format!(
            "qianxing-quickstart-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(&base).expect("创建临时运行目录失败");
    base
}

/// 一律从 `cwd` 启动真 binary：首跑链条的落点判据就是"启动目录不该被写脏"。
fn run(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(binary())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("启动 qx-cli 失败");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

fn count_files(dir: &Path) -> usize {
    let mut stack = vec![dir.to_path_buf()];
    let mut files = 0_usize;
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files += 1;
            }
        }
    }
    files
}

/// 屏幕上出现过的结果指纹集合：一轮链条只该有一个 `result_hash`。
fn result_hashes(text: &str) -> Vec<String> {
    let mut hashes = text
        .split_whitespace()
        .filter(|token| token.starts_with("result_hash="))
        .map(|token| token.trim_start_matches("result_hash=").to_string())
        .collect::<Vec<_>>();
    hashes.sort();
    hashes.dedup();
    hashes
}

/// 取「下一步三条命令」那一栏：只有缩进两格、且以这台机器上真敲得动的程序名开头的行才算指路。
fn advertised_next_steps(text: &str) -> Vec<String> {
    let position = text
        .find("下一步三条命令：")
        .unwrap_or_else(|| panic!("quickstart 没有印出下一步指路:\n{text}"));
    let indent = format!("  {} ", program());
    text[position..]
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with(indent.as_str()))
        .map(|line| line.trim_start().to_string())
        .collect()
}

/// 一条命令 == 逐条敲：六步、份数、落点、EvidenceBundle 与结果指纹逐项对照。
#[test]
fn one_command_lands_the_same_chain_as_the_command_by_command_chain() {
    let base = temp_base("chain");
    let project = base.join("project");
    let project_text = project.to_string_lossy().into_owned().replace('\\', "/");
    let deploy_data = repository_root().join("deploy").join("data");
    let deploy_before = count_files(&deploy_data);
    let (code, stdout, stderr) = run(
        &base,
        &["quickstart", &project.to_string_lossy(), "--json-result"],
    );
    assert_eq!(code, 0, "quickstart 首跑失败: {stderr}");
    assert!(
        stdout.contains("[Backtest · Preflight] ready=true instrument="),
        "内置策略回测必须先展示只读预检结果：\n{stdout}"
    );
    let names = program();
    let done = stdout
        .lines()
        .filter(|line| line.starts_with("[完成] "))
        .collect::<Vec<_>>();
    let expected = [
        ("建项目", "init"),
        ("静态检查", "doctor"),
        ("跑一轮回测", "backtest"),
        ("复核摘要并生成 EvidenceBundle", "report"),
        ("离线核验证据包", "evidence"),
        ("看安全状态", "status"),
    ];
    assert_eq!(
        done.len(),
        expected.len(),
        "首跑必须正好印六句 [完成]，实际 {} 句:\n{stdout}",
        done.len()
    );
    for (index, (label, entry)) in expected.iter().enumerate() {
        assert!(
            done[index].starts_with(&format!("[完成] {label}：{names} {entry} ")),
            "第 {} 步的落点不对: {}",
            index + 1,
            done[index]
        );
    }
    assert_eq!(
        count_files(&project),
        EXPECTED_PROJECT_FILES,
        "首跑落盘份数与文档口径不符：{} 里 {} 份",
        project.display(),
        count_files(&project)
    );
    let evidence_path = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[Report] evidence="))
        .map(PathBuf::from)
        .expect("首跑报告应生成 EvidenceBundle 并回显其路径");
    assert!(
        evidence_path.is_file(),
        "EvidenceBundle 不存在: {}",
        evidence_path.display()
    );
    assert!(
        evidence_path.starts_with(&project),
        "EvidenceBundle 写出首跑项目目录"
    );
    assert!(
        stdout.contains("\"operation\":\"run-evidence-input-and-artifact-verified\""),
        "quickstart 必须真的执行离线 EvidenceBundle 校验:\n{stdout}"
    );
    let hashes = result_hashes(&stdout);
    assert_eq!(
        hashes.len(),
        1,
        "一条链条只该有一个 result_hash，实际 {hashes:?}"
    );
    let result = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[QuickstartResult] "))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("机器结果必须是 JSON"))
        .expect("--json-result 必须输出版本化机器结果");
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["operation"], "quickstart-result");
    assert_eq!(result["profile"], "builtin");
    assert!(result["verification"]["integrity_verified"]
        .as_bool()
        .unwrap_or(false));
    assert!(result["verification"]["input_identity_recomputed"]
        .as_bool()
        .unwrap_or(false));
    assert_eq!(result["verification"]["result_recomputed"], false);
    let evidence = <qx_spec::EvidenceBundle as qx_spec::FoundationDocument>::from_json(
        &std::fs::read_to_string(&evidence_path).expect("证据包必须可读"),
    )
    .expect("证据包必须可解析");
    let qx_spec::EvidenceGeneration::Run(run_evidence) = evidence.generation else {
        panic!("首跑 EvidenceBundle 必须使用 run generation");
    };
    assert_eq!(result["run"]["run_id"], run_evidence.run.run_id);
    assert_eq!(result["run"]["result_hash"], run_evidence.run.result_hash);
    assert_eq!(
        result["run"]["data_fingerprint"],
        run_evidence.run.data_fingerprint
    );
    assert_eq!(
        result["run"]["result_hash"].as_str(),
        hashes.first().map(String::as_str)
    );
    assert_eq!(
        PathBuf::from(result["evidence_bundle_path"].as_str().expect("证据包路径")),
        evidence_path
    );
    assert!(
        stdout.contains(&format!(
            "EvidenceBundle 已离线核验：{}",
            evidence_path.display()
        )),
        "成功收尾应明确打印已核验的证据包落点:\n{stdout}"
    );
    // 屏幕上声明的每一份产物落点都必须在项目里：裸相对路径或写到启动目录都算跑偏。
    let mut declared = 0_usize;
    for token in stdout.split_whitespace() {
        let Some(key) = ["summary=", "equity=", "fills=", "path=", "data_dir="]
            .iter()
            .find(|key| token.starts_with(**key))
        else {
            continue;
        };
        let value = &token[key.len()..];
        // 同名键也挂在计数字段上（`[Strategy · Backtest] … fills=1`），只把带目录分隔符的
        // 值当落点判：相对路径同样含分隔符，所以"产物写到别处"仍然咬得住。
        if !value.contains('/') && !value.contains('\\') {
            continue;
        }
        assert!(
            value.replace('\\', "/").starts_with(&project_text),
            "产物写到了使用者指定的目录之外: {token}"
        );
        declared += 1;
    }
    assert!(
        declared >= 4,
        "首跑至少要声明 summary/equity/fills/run.json 四份落点，实际 {declared} 份:\n{stdout}"
    );
    assert!(
        !base.join("data").exists(),
        "启动目录被写了产物: {}",
        base.join("data").display()
    );
    assert_eq!(
        count_files(&deploy_data),
        deploy_before,
        "quickstart 弄脏了仓库的 deploy/data（发布口径要求工作树只读）"
    );
    // 对照链在项目目录之外另起一棵：`temp_base` 只建了 base，这一层得自己建。
    let direct = base.join("direct");
    std::fs::create_dir_all(&direct).expect("创建对照链目录失败");
    let direct_runtime = direct.join("qianxing.runtime.json");
    let (code, _, stderr) = run(
        &direct,
        &[
            "init",
            &direct_runtime.to_string_lossy(),
            "--strategy",
            "macd",
        ],
    );
    assert_eq!(code, 0, "逐条敲的对照链 init 失败: {stderr}");
    let (code, direct_stdout, stderr) =
        run(&direct, &["backtest", &direct_runtime.to_string_lossy()]);
    assert_eq!(code, 0, "逐条敲的对照链 backtest 失败: {stderr}");
    assert_eq!(
        result_hashes(&direct_stdout),
        hashes,
        "quickstart 的结果指纹与同一输入的逐条敲不等"
    );
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn multi_venue_quickstart_runs_the_composition_report_and_evidence_chain_offline() {
    let base = temp_base("multi venue chain");
    let project = base.join("project with spaces");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "multi-venue",
            "--html",
            "--json-result",
        ],
    );
    assert_eq!(code, 0, "multi-venue quickstart failed: {stderr}\n{stdout}");
    assert!(
        stdout.contains("backtest multi-builtin cross_venue_arbitrage"),
        "首跑必须进入真实双腿内置回测入口：\n{stdout}"
    );
    assert!(
        stdout.contains("[Multi-leg · Attribution] strategy=builtin-cross_venue_arbitrage-multi"),
        "双腿回测必须输出组合归因：\n{stdout}"
    );
    assert!(
        stdout.contains("input_kind=multi-barframe") && stdout.contains("[Report] evidence="),
        "report 必须复核双腿输入并生成组合 EvidenceBundle：\n{stdout}"
    );
    assert!(
        stdout.contains("[Report] html=")
            && stdout.contains("[Report] equity_svg=")
            && stdout.contains("[Report] fills_svg=")
            && stdout.contains("[Report] monthly_svg="),
        "--html 必须生成组合可视化报告：\n{stdout}"
    );
    assert!(
        stdout.contains("\"operation\":\"run-evidence-input-and-artifact-verified\""),
        "quickstart 必须实际执行 EvidenceBundle 离线校验：\n{stdout}"
    );
    assert!(
        stdout.contains("network_accessed=false orders_sent=false"),
        "状态输出必须证明首跑未访问网络或发送订单：\n{stdout}"
    );
    let result = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[QuickstartResult] "))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("结果必须是 JSON"))
        .expect("--json-result 必须输出机器结果");
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["profile"], "multi-venue");
    assert_eq!(result["verification"]["integrity_verified"], true);
    assert_eq!(result["verification"]["input_identity_recomputed"], true);
    assert!(
        result["run"]["run_id"]
            .as_str()
            .is_some_and(|run_id| run_id.starts_with("multi-composition:")),
        "机器结果必须指向组合运行身份：{}",
        result
    );
    let report = PathBuf::from(
        result["report_html_path"]
            .as_str()
            .expect("HTML path should be present"),
    );
    let evidence = PathBuf::from(
        result["evidence_bundle_path"]
            .as_str()
            .expect("evidence path should be present"),
    );
    assert!(
        report.is_file(),
        "组合 HTML 报告不存在: {}",
        report.display()
    );
    assert!(
        evidence.is_file(),
        "组合 EvidenceBundle 不存在: {}",
        evidence.display()
    );
    assert!(report.starts_with(&project));
    assert!(evidence.starts_with(&project));
}

#[test]
fn multi_venue_quickstart_rejects_an_unbound_strategy_before_writing() {
    let base = temp_base("multi venue strategy rejection");
    let project = base.join("project");
    let (code, _, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "multi-venue",
            "--strategy",
            "macd",
        ],
    );
    assert_eq!(code, 2);
    assert!(stderr.contains("固定使用模板策略 cross_venue_arbitrage"));
    assert!(!project.exists(), "拒绝的首跑不能留下半成品目录");
}

/// A 股首跑用内置样例离线完成同一条项目链，不连接行情源或交易所。
#[test]
fn ashare_profile_runs_the_full_offline_quickstart_chain() {
    let base = temp_base("ashare");
    let project = base.join("project");
    let deploy_data = repository_root().join("deploy").join("data");
    let deploy_before = count_files(&deploy_data);
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "ashare",
        ],
    );
    assert_eq!(code, 0, "A 股 quickstart 失败: {stderr}");
    assert!(
        stdout.contains("[Backtest · Preflight] ready=true instrument=000001.SZSE"),
        "A 股回测必须先展示标的与预检结果：\n{stdout}"
    );
    assert!(
        stdout.contains("使用 ashare profile"),
        "缺少 profile 声明:\n{stdout}"
    );
    assert!(
        stdout.contains("profile=ashare")
            && stdout.contains("bars=6 fills=1")
            && stdout.contains("instrument=000001.SZSE"),
        "A 股首跑没有复用 A 股样例回测链:\n{stdout}"
    );
    assert!(
        stdout.contains("network_accessed=false orders_sent=false"),
        "本地 A 股样例首跑不得访问网络或发送订单:\n{stdout}"
    );
    assert_eq!(
        stdout.matches("[完成] ").count(),
        6,
        "A 股 quickstart 必须完成六步:\n{stdout}"
    );
    assert_eq!(
        count_files(&project),
        17,
        "A 股首跑落盘份数与当前 init/回测产物不一致"
    );
    assert!(
        stdout.contains("\"operation\":\"run-evidence-input-and-artifact-verified\""),
        "A 股 quickstart 也必须实际离线核验 EvidenceBundle:\n{stdout}"
    );
    assert!(
        !base.join("data").exists(),
        "A 股 quickstart 把产物写到了启动目录"
    );
    assert_eq!(
        count_files(&deploy_data),
        deploy_before,
        "A 股 quickstart 改动了仓库 deploy/data"
    );
    assert_eq!(
        result_hashes(&stdout).len(),
        1,
        "A 股首跑应产生单一结果指纹"
    );

    let steps = advertised_next_steps(&stdout);
    assert_eq!(steps.len(), 3, "A 股首跑必须提供三条下一步命令");
    for step in steps {
        let args = step.split_whitespace().skip(1).collect::<Vec<_>>();
        let (code, _, stderr) = run(&base, &args);
        assert_eq!(code, 0, "A 股首跑指路命令跑不通: {step}\n{stderr}");
    }
    let _ = std::fs::remove_dir_all(base);
}

/// Paper gets a separate, honest first-run flow: a local synthetic L1 quote is
/// processed by Scheduler → Strategy → Paper Execution → Ledger, with no network.
#[test]
fn paper_profile_runs_the_full_local_paper_chain_without_exchange_access() {
    let base = temp_base("paper");
    let project = base.join("paper project");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "paper",
            "--json-result",
        ],
    );
    assert_eq!(code, 0, "Paper quickstart 失败: {stderr}");
    assert!(
        stdout.contains("依次执行 4 步（建项目 → 静态检查 → Paper 主链路 → 安全状态）"),
        "Paper 首跑必须公开自己的四步链路:\n{stdout}"
    );
    for step in ["建项目", "静态检查", "Paper 主链路", "安全状态"] {
        assert!(
            stdout.contains(&format!("[完成] {step}：")),
            "Paper 首跑缺少已完成步骤 {step}:\n{stdout}"
        );
    }
    assert!(
        stdout.contains("本地合成 L1 报价"),
        "必须说明 Paper 行情来源: {stdout}"
    );
    assert!(
        stdout.contains("不联网、不读取密钥、不连接交易所、不发送实盘订单"),
        "必须明确 Paper 副作用边界: {stdout}"
    );
    let result_line = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[QuickstartPaperResult] "))
        .expect("必须输出 Python 包可消费的 Paper 首跑结果");
    let result: serde_json::Value =
        serde_json::from_str(result_line).expect("Paper 结果必须是 JSON");
    assert_eq!(result["profile"], "paper");
    assert!(result["new_orders"].as_u64().unwrap_or_default() > 0);
    assert!(result["new_ledger_entries"].as_u64().unwrap_or_default() > 0);
    assert_eq!(result["quote_source"], "local_synthetic_l1");
    assert_eq!(result["network_accessed"], false);
    assert_eq!(result["credentials_loaded"], false);
    assert_eq!(result["live_orders_submitted"], false);
    let machine_result = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[QuickstartResult] "))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("机器结果必须是 JSON"))
        .expect("--json-result 必须输出版本化机器结果");
    assert_eq!(machine_result["schema_version"], 1);
    assert_eq!(machine_result["profile"], "paper");
    assert!(
        machine_result["paper"]["new_orders"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
    assert_eq!(machine_result["report_html_path"], serde_json::Value::Null);
    assert!(project.join("qianxing.runtime.json").is_file());
    assert!(!base.join("data").exists(), "Paper 首跑不得污染启动目录");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn paper_quickstart_rejects_force_before_writing() {
    let base = temp_base("paper-force");
    let project = base.join("paper project");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "paper",
            "--force",
        ],
    );
    assert_eq!(
        code, 2,
        "Paper ledger state must never be silently reset: {stdout}"
    );
    assert!(stderr.contains("不支持 --force"), "{stderr}");
    assert!(!project.exists(), "拒绝覆盖必须发生在创建项目之前");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn paper_quickstart_preserves_existing_project_files() {
    let base = temp_base("paper-existing");
    let project = base.join("paper project");
    std::fs::create_dir_all(&project).expect("预置 Paper 项目目录");
    let sentinel = project.join("ledger.jsonl");
    std::fs::write(&sentinel, "existing-ledger-fact\n").expect("预置账本事实");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "paper",
        ],
    );
    assert_eq!(code, 2, "Paper 首跑不得复用现存项目: {stdout}");
    assert!(stderr.contains("新的空目录"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&sentinel).expect("账本事实仍可读取"),
        "existing-ledger-fact\n"
    );
    assert!(
        !project.join("qianxing.runtime.json").exists(),
        "拒绝必须发生在任何项目文件写入之前"
    );
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn paper_quickstart_rejects_backtest_only_options_before_writing() {
    for (suffix, option) in [("html", "--html"), ("strategy", "--strategy")] {
        let base = temp_base(&format!("paper-{suffix}"));
        let project = base.join("paper project");
        let mut args = vec![
            "quickstart".to_owned(),
            project.to_string_lossy().into_owned(),
            "--profile".to_owned(),
            "paper".to_owned(),
            option.to_owned(),
        ];
        if option == "--strategy" {
            args.push("ema_cross".to_owned());
        }
        let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
        let (code, stdout, stderr) = run(&base, &borrowed);
        assert_eq!(code, 2, "Paper quickstart 不接受 {option}: {stdout}");
        assert!(stderr.contains("不接受 --html 或 --strategy"), "{stderr}");
        assert!(!project.exists(), "拒绝必须发生在创建项目之前");
        let _ = std::fs::remove_dir_all(base);
    }
}

#[cfg(unix)]
#[test]
fn paper_quickstart_rejects_symlink_project_root() {
    use std::os::unix::fs::symlink;

    let base = temp_base("paper-symlink");
    let target = base.join("paper-target");
    let project = base.join("paper-link");
    std::fs::create_dir(&target).expect("创建 Paper 目标目录");
    symlink(&target, &project).expect("创建 Paper 项目符号链接");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "paper",
        ],
    );
    assert_eq!(code, 2, "Paper 根路径符号链接必须失败关闭: {stdout}");
    assert!(stderr.contains("目录符号链接"), "{stderr}");
    assert!(
        !target.join("qianxing.runtime.json").exists(),
        "拒绝符号链接必须发生在目标目录写入之前"
    );
    let _ = std::fs::remove_dir_all(base);
}

/// 只有已经实现完整首跑链的 profile 才能通过 quickstart 参数校验。
#[test]
fn unknown_quickstart_profile_is_rejected_before_writing() {
    let base = temp_base("unsupported-profile");
    let project = base.join("project");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "not-a-profile",
        ],
    );
    assert_eq!(code, 2, "未实现完整首跑链的 profile 必须拒绝");
    assert!(
        stderr.contains("not-a-profile"),
        "拒绝信息应由 profile 枚举指出可用值: {stderr}"
    );
    assert!(stdout.is_empty(), "参数拒绝前不应开始 quickstart: {stdout}");
    assert!(!project.exists(), "不支持的 profile 不得创建项目目录");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn ccxt_quickstart_rejects_invalid_window_before_writing() {
    let base = temp_base("ccxt-invalid-window");
    let project = base.join("project");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "ccxt",
            "--days",
            "0",
        ],
    );
    assert_eq!(code, 2, "非法窗口必须 fail closed");
    assert!(
        !stdout.contains("quickstart 使用"),
        "参数拒绝前不得开始 quickstart: {stdout}"
    );
    assert!(stderr.contains("--days 必须在 1 到 365 之间"), "{stderr}");
    assert!(!project.exists(), "非法窗口不得创建项目目录");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn ccxt_spot_quickstart_rejects_non_binance_before_writing() {
    let base = temp_base("ccxt-spot-non-binance");
    let project = base.join("project");
    let (code, stdout, stderr) = run(
        &base,
        &[
            "quickstart",
            &project.to_string_lossy(),
            "--profile",
            "ccxt",
            "--exchange",
            "okx",
            "--market-type",
            "spot",
        ],
    );
    assert_eq!(code, 2, "当前只读 Spot 首跑必须限于 Binance");
    assert!(
        !stdout.contains("quickstart 使用"),
        "Spot 交易所不匹配时不能开始 quickstart: {stdout}"
    );
    assert!(
        stderr.contains("spot quickstart 仅支持 Binance"),
        "{stderr}"
    );
    assert!(!project.exists(), "Spot 交易所不匹配时不能创建项目目录");
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn ccxt_only_options_are_rejected_for_offline_quickstart_before_writing() {
    let base = temp_base("ccxt-option-on-builtin");
    let project = base.join("project");
    let (code, stdout, stderr) = run(
        &base,
        &["quickstart", &project.to_string_lossy(), "--days", "7"],
    );
    assert_eq!(code, 2, "不能静默忽略 CCXT 专属选项");
    assert!(
        !stdout.contains("quickstart 使用"),
        "配置错误前不得开始 quickstart: {stdout}"
    );
    assert!(stderr.contains("仅适用于 --profile ccxt"), "{stderr}");
    assert!(!project.exists(), "profile 不匹配时不得创建项目目录");
    let _ = std::fs::remove_dir_all(base);
}

/// 指路的三条命令逐条照抄必须退 0（#261）。
#[test]
fn advertised_next_steps_run_as_printed() {
    let base = temp_base("hints");
    let project = base.join("project");
    let (code, stdout, stderr) = run(&base, &["quickstart", &project.to_string_lossy()]);
    assert_eq!(code, 0, "quickstart 首跑失败: {stderr}");
    assert!(
        !stdout.lines().any(|line| line.starts_with("下一步：")),
        "quickstart 不应混入内部 init 的单步指路；它会打印自己的完整流程：\n{stdout}"
    );
    let steps = advertised_next_steps(&stdout);
    assert_eq!(steps.len(), 3, "下一步指路必须是三条:\n{stdout}");
    for step in &steps {
        let args = step.split_whitespace().skip(1).collect::<Vec<_>>();
        for argument in &args {
            assert!(
                !argument.contains(' '),
                "参数含空白，切分会失真: {argument}"
            );
        }
        let (code, _, stderr) = run(&base, &args);
        assert_eq!(code, 0, "指路命令照抄跑不通: {step}\n{stderr}");
    }
    assert!(
        !steps.iter().any(|step| step.contains("paper-check")),
        "paper-check 不属于这条链的指路命令: {steps:?}"
    );
    assert!(
        stdout.contains("paper-check") && stdout.contains("paper profile"),
        "收尾句要如实交代 paper-check 的前置条件，而不是把它当成一条能敲的命令:\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(base);
}

/// 止步的那一步：回显原文命令、以 2 退出、不动已有文件；`--force` 是唯一的自愈出口。
#[test]
fn second_run_without_force_stops_at_the_first_step() {
    let base = temp_base("stop");
    let project = base.join("project");
    let (code, _, stderr) = run(&base, &["quickstart", &project.to_string_lossy()]);
    assert_eq!(code, 0, "quickstart 首跑失败: {stderr}");
    let files_before = count_files(&project);
    let names = program();
    let runtime = project.join("qianxing.runtime.json");
    let (code, stdout, stderr) = run(&base, &["quickstart", &project.to_string_lossy()]);
    assert_eq!(
        code, 2,
        "已存在的项目不带 --force 重跑必须止步并以 2 退出:\n{stdout}"
    );
    assert!(
        stderr.contains("[止步] 建项目 失败"),
        "止步文案要点名失败的那一步: {stderr}"
    );
    let init_command = stderr
        .lines()
        .find(|line| line.starts_with("  这一步的原文命令："))
        .expect("必须回显那一步的原文命令");
    let expected_init_command = format!("{names} init {}", runtime.display()).replace('\\', "/");
    let actual_init_command = init_command.replace('\\', "/");
    assert!(
        actual_init_command.contains(&expected_init_command)
            && actual_init_command.ends_with("--strategy macd"),
        "必须回显完整的 init 命令（含策略参数）: actual={actual_init_command:?}, expected-prefix={expected_init_command:?}"
    );
    assert!(
        stderr.replace('\\', "/").contains(&format!(
            "确认覆盖项目文件后从头重跑：{names} quickstart {} --force",
            project.display().to_string().replace('\\', "/")
        )),
        "必须给出重跑整条链条的写法: {stderr}"
    );
    assert!(
        !stdout.contains("[完成] "),
        "止步之后不许再印完成行: {stdout}"
    );
    assert_eq!(
        count_files(&project),
        files_before,
        "止步的那一步动了已有文件"
    );
    let (code, stdout, stderr) = run(
        &base,
        &["quickstart", &project.to_string_lossy(), "--force"],
    );
    assert_eq!(code, 0, "--force 必须把整条链条重走完: {stderr}");
    assert_eq!(
        stdout.matches("[完成] ").count(),
        6,
        "--force 重跑的六步不齐:\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(base);
}

/// 显式启用 HTML 时，首跑要输出可直接打开的报告和三个配套 SVG，且都在项目目录内。
#[test]
fn html_option_writes_the_interactive_report_bundle_without_changing_backtest_identity() {
    let base = temp_base("html");
    let project = base.join("project");
    let (code, stdout, stderr) = run(&base, &["quickstart", &project.to_string_lossy(), "--html"]);
    assert_eq!(code, 0, "quickstart --html 失败: {stderr}");
    assert!(
        stdout.contains("[完成] 复核摘要并生成 EvidenceBundle：")
            && stdout.contains(" report ")
            && stdout.contains("--html"),
        "报告步骤没有回显实际使用的 HTML 命令:\n{stdout}"
    );
    assert_eq!(
        count_files(&project),
        EXPECTED_PROJECT_FILES + 4,
        "HTML 选项应只增加 HTML 和三张 SVG 报告工件"
    );
    let html = stdout
        .lines()
        .find_map(|line| line.strip_prefix("[Report] html="))
        .map(PathBuf::from)
        .expect("report --html 应回显 HTML 路径");
    assert!(html.is_file(), "HTML 报告不存在: {}", html.display());
    assert!(
        html.starts_with(&project),
        "HTML 报告写出项目目录: {}",
        html.display()
    );
    let parent = html.parent().expect("HTML 报告有父目录");
    let stem = html
        .file_stem()
        .expect("HTML 报告有文件名")
        .to_string_lossy();
    for suffix in ["equity.svg", "fills.svg", "monthly.svg"] {
        let asset = parent.join(format!("{stem}.{suffix}"));
        assert!(asset.is_file(), "缺少报告图表 {}", asset.display());
        assert!(
            asset.starts_with(&project),
            "图表写出项目目录: {}",
            asset.display()
        );
    }
    assert_eq!(result_hashes(&stdout).len(), 1, "HTML 导出不应重新运行回测");
    let _ = std::fs::remove_dir_all(base);
}
