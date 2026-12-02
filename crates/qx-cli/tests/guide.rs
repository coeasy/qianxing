use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

fn isolated_directory() -> std::path::PathBuf {
    static SERIAL: AtomicUsize = AtomicUsize::new(0);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "qx-cli-guide-e2e-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
    std::fs::create_dir_all(&root).expect("create isolated guide working directory");
    root
}

fn files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).expect("read guide project directory") {
            let path = entry.expect("read guide directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn contains_result_hash(value: &serde_json::Value, expected: &str) -> bool {
    match value {
        serde_json::Value::Object(fields) => {
            fields
                .get("result_hash")
                .and_then(serde_json::Value::as_str)
                == Some(expected)
                || fields
                    .values()
                    .any(|child| contains_result_hash(child, expected))
        }
        serde_json::Value::Array(values) => values
            .iter()
            .any(|child| contains_result_hash(child, expected)),
        _ => false,
    }
}

#[test]
fn role_guides_are_reachable_and_keep_the_first_report_path_within_five_steps() {
    let binary = env!("CARGO_BIN_EXE_qx-cli");
    let cases = [
        ("researcher", "研究者 / Researcher"),
        ("strategy-author", "策略作者 / Strategy author"),
        ("operator", "运维 / Operator"),
        ("integrator", "集成者 / Integrator"),
    ];
    for (role, heading) in cases {
        let output = Command::new(binary)
            .args(["guide", role])
            .env_remove("QX_DEPLOY_DIR")
            .env_remove("QX_PYTHON")
            .output()
            .unwrap_or_else(|error| panic!("run qx-cli guide {role}: {error}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{role}: {stderr}");
        assert!(stdout.contains(heading), "missing role heading: {stdout}");
        let steps = stdout
            .lines()
            .filter(|line| {
                line.trim_start()
                    .chars()
                    .next()
                    .is_some_and(|first| ('1'..='5').contains(&first))
                    && line.trim_start().as_bytes().get(1) == Some(&b'.')
            })
            .count();
        assert_eq!(steps, 5, "{role} must give five actionable steps at most");
        let copyable_command = if role == "integrator" {
            "cargo run --manifest-path examples/rust-sdk-quickstart/Cargo.toml --locked --release"
        } else {
            "qx-cli "
        };
        assert!(
            stdout.contains(copyable_command),
            "guide must include its copyable first command: {stdout}"
        );
        assert!(
            stdout.contains("术语 / Terms"),
            "missing bilingual terms: {stdout}"
        );
    }

    let index = Command::new(binary)
        .arg("guide")
        .output()
        .expect("run qx-cli guide index");
    let stdout = String::from_utf8_lossy(&index.stdout);
    assert_eq!(index.status.code(), Some(0));
    assert!(stdout.contains("qx-cli guide researcher"));
    assert!(stdout.contains("qx-cli quickstart ./qianxing-demo"));
}

#[test]
fn guide_json_lists_four_machine_readable_five_step_paths() {
    let output = Command::new(env!("CARGO_BIN_EXE_qx-cli"))
        .args(["guide", "--json"])
        .output()
        .expect("run qx-cli guide --json");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let document: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("guide --json emits one JSON document");
    assert_eq!(document["schema_version"], 1);
    let audiences = document["audiences"]
        .as_array()
        .expect("guide JSON audiences is an array");
    assert_eq!(
        audiences
            .iter()
            .map(|audience| audience["id"].as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        ["researcher", "strategy-author", "operator", "integrator"]
    );
    for audience in audiences {
        let steps = audience["steps"]
            .as_array()
            .expect("each audience has structured steps");
        assert_eq!(steps.len(), 5, "{}", audience["id"]);
        for (index, step) in steps.iter().enumerate() {
            assert_eq!(step["number"], index as u64 + 1);
            assert!(step["action"].as_str().is_some());
            assert!(step["result"].as_str().is_some());
            if let Some(command) = step["command"].as_str() {
                assert!(
                    command.starts_with("qx-cli ") || command.starts_with("cargo "),
                    "guide commands must be copyable shell commands: {command}"
                );
            }
        }
        assert_eq!(audience["terms"].as_array().map(Vec::len), Some(3));
    }
}

#[test]
fn integrator_guide_points_to_the_published_standalone_sdk_consumer() {
    let output = Command::new(env!("CARGO_BIN_EXE_qx-cli"))
        .args(["guide", "--json", "integrator"])
        .output()
        .expect("run integrator guide JSON");
    assert_eq!(output.status.code(), Some(0));
    let document: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("integrator guide JSON");
    let steps = document["audiences"][0]["steps"]
        .as_array()
        .expect("integrator steps");
    assert_eq!(steps.len(), 5);
    assert_eq!(
        steps[0]["command"],
        "cargo run --manifest-path examples/rust-sdk-quickstart/Cargo.toml --locked --release"
    );
    assert_eq!(
        steps[1]["command"],
        "qx-cli plan schema-registry maturity/schema-registry.json --json"
    );
    assert!(steps[2..].iter().all(|step| step["command"].is_null()));

    let repository = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let example = repository.join("examples/rust-sdk-quickstart");
    let cargo_toml = std::fs::read_to_string(example.join("Cargo.toml"))
        .expect("standalone SDK consumer manifest exists");
    let readme = std::fs::read_to_string(example.join("README.md"))
        .expect("standalone SDK consumer instructions exist");
    let source = std::fs::read_to_string(example.join("src/main.rs"))
        .expect("standalone SDK consumer source exists");
    assert!(cargo_toml.contains("qx-sdk = \"0.4.2\""));
    assert!(readme.contains("cargo run --locked --release"));
    for api in ["validate_dataset", "run_backtest", "verify_run"] {
        assert!(source.contains(api), "SDK quickstart must exercise {api}");
    }
}

#[test]
fn guide_json_can_select_one_audience() {
    let output = Command::new(env!("CARGO_BIN_EXE_qx-cli"))
        .args(["guide", "--json", "operator"])
        .output()
        .expect("run qx-cli guide --json operator");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let document: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("filtered guide emits JSON");
    assert_eq!(document["schema_version"], 1);
    let audiences = document["audiences"]
        .as_array()
        .expect("guide JSON audiences is an array");
    assert_eq!(audiences.len(), 1);
    assert_eq!(audiences[0]["id"], "operator");
}

#[test]
fn researcher_guide_command_produces_a_report_that_can_be_read_back() {
    let binary = env!("CARGO_BIN_EXE_qx-cli");
    let guide = Command::new(binary)
        .args(["guide", "researcher"])
        .output()
        .expect("run researcher guide");
    let guide_text = String::from_utf8_lossy(&guide.stdout);
    let first_step = guide_text
        .lines()
        .find(|line| line.contains("quickstart ./qianxing-demo"))
        .expect("researcher guide must advertise its first-run command");
    let command = first_step
        .split('`')
        .nth(1)
        .expect("first-run command must be quoted for copying");
    let mut tokens = command.split_whitespace();
    assert_eq!(tokens.next(), Some("qx-cli"));
    let args = tokens.collect::<Vec<_>>();
    let working = isolated_directory();
    let first_run = Command::new(binary)
        .current_dir(&working)
        .args(args)
        .env_remove("QX_DEPLOY_DIR")
        .env_remove("QX_PYTHON")
        .output()
        .expect("run the command printed by the researcher guide");
    let first_text = String::from_utf8_lossy(&first_run.stdout);
    let first_error = String::from_utf8_lossy(&first_run.stderr);
    assert_eq!(first_run.status.code(), Some(0), "{first_error}");
    assert!(
        first_text.contains("[完成] 复核摘要并生成 EvidenceBundle"),
        "{first_text}"
    );
    let result_hash = first_text
        .split("result_hash=")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .expect("first-run report must print its result_hash");
    let project = working.join("qianxing-demo");
    let project_files = files_under(&project);
    assert!(
        project_files
            .iter()
            .any(|path| path.to_string_lossy().ends_with(".summary.json")),
        "quickstart must leave a summary artifact under the project directory"
    );

    let report = Command::new(binary)
        .current_dir(&working)
        .args(["report", "./qianxing-demo/qianxing.runtime.json", "--json"])
        .output()
        .expect("read back the guide-generated report");
    let report_text = String::from_utf8_lossy(&report.stdout);
    let report_error = String::from_utf8_lossy(&report.stderr);
    assert_eq!(report.status.code(), Some(0), "{report_error}");
    let report_json: serde_json::Value =
        serde_json::from_str(&report_text).expect("report --json emits one JSON value");
    assert!(
        contains_result_hash(&report_json, result_hash),
        "read-back report must refer to the quickstart result {result_hash}: {report_json}"
    );
    std::fs::remove_dir_all(working).expect("remove isolated guide project");
}
