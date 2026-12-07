//! End-to-end tests for the rp-eval command and its CI exit codes.
#[path = "../examples/workflow_eval/fixture.rs"]
mod fixture;

use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::tempdir;

const ECHO: &str = r#"
name: echo
nodes:
  - {id: start, type: start}
  - id: response
    type: response
    config:
      output: {data: start.payload}
edges: [{from: start, to: response}]
"#;

fn command(baseline: &Path, candidate: &Path, cases: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rp-eval"));
    command.args([baseline, candidate, cases]);
    command
}

fn run(baseline: &str, candidate: &str, jsonl: &str, options: &[&str]) -> Output {
    let dir = tempdir().unwrap();
    let files =
        ["baseline.yaml", "candidate.yaml", "cases.jsonl"].map(|name| dir.path().join(name));
    for (path, content) in files.iter().zip([baseline, candidate, jsonl]) {
        fs::write(path, content).unwrap();
    }
    command(&files[0], &files[1], &files[2])
        .args(options)
        .output()
        .unwrap()
}

fn report(output: Output, expected_exit: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

const ONE_CASE: &str =
    r#"{"id":"one","input":{"payload":1},"checks":[{"path":"/data","expected":1}]}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn critical_ticket_blocks_a_better_candidate_using_real_generate_nodes() {
    let server = fixture::start().await;
    let dir = fixture::dir();
    let output = command(
        &dir.join("baseline.yaml"),
        &dir.join("candidate.yaml"),
        &dir.join("cases.jsonl"),
    )
    .env("RP_EVAL_DEMO_PORT", server.address().port().to_string())
    .env("NO_PROXY", "127.0.0.1")
    .output()
    .unwrap();
    let report = report(output, 1);
    server.verify().await;
    let summary = &report["summary"];
    assert_eq!(summary["cases"], 3);
    assert_eq!(summary["baseline"]["passed_cases"], 1);
    assert_eq!(summary["candidate"]["passed_cases"], 2);
    assert_eq!(summary["improved_cases"], 2);
    assert_eq!(summary["regressed_cases"], 1);
    assert_eq!(
        report["gate"]["reasons"],
        json!([{"code":"critical_mismatch","case_id":"account-takeover","path":"/route"}])
    );
    let critical = &report["cases"][2]["fields"][0];
    assert_eq!(critical["change"], "regressed");
    assert_eq!(critical["baseline"]["value"], "escalate");
    assert_eq!(critical["candidate"]["value"], "self_service");
}

#[test]
fn checks_json_types_root_pointer_and_distinguishes_missing_from_null() {
    let payload = json!({"a/b":[{"~key":null}],"number":"2"});
    let case = json!({"id":"nested","input":{"payload":payload},"checks":[
        {"path":"","expected":{"data":payload}},
        {"path":"/data/a~1b/0/~0key","expected":null},
        {"path":"/data/absent","expected":null,"critical":true},
        {"path":"/data/number","expected":2}
    ]});
    let result = report(
        run(ECHO, ECHO, &case.to_string(), &["--min-pass-percent", "0"]),
        1,
    );
    let fields = &result["cases"][0]["fields"];
    assert_eq!(fields[0]["change"], "passed_both");
    assert_eq!(
        fields[1]["candidate"],
        json!({"state":"present","value":null})
    );
    assert_eq!(fields[2]["candidate"], json!({"state":"missing"}));
    assert_eq!(fields[3]["change"], "failed_both");
    assert_eq!(result["summary"]["candidate"]["passed_fields"], 2);
    assert_eq!(result["gate"]["reasons"][0]["code"], "critical_mismatch");
}

#[test]
fn gate_boundaries_use_whole_cases_and_the_unrounded_rate() {
    let alternate = ECHO.replace("start.payload", "start.alt");
    let lines = [(1,0), (0,1), (0,1)].into_iter().enumerate().map(|(id, (payload, alt))| {
        json!({"id":id.to_string(),"input":{"payload":payload,"alt":alt},"checks":[{"path":"/data","expected":1}]}).to_string()
    }).collect::<Vec<_>>().join("\n");
    let passing = report(
        run(
            ECHO,
            &alternate,
            &lines,
            &["--max-regressions", "1", "--min-pass-percent", "66"],
        ),
        0,
    );
    assert_eq!(passing["gate"]["passed"], true);
    let blocked = report(
        run(
            ECHO,
            &alternate,
            &lines,
            &["--max-regressions", "0", "--min-pass-percent", "67"],
        ),
        1,
    );
    assert_eq!(
        blocked["gate"]["reasons"],
        json!([{"code":"below_min_pass_percent"},{"code":"too_many_regressions"}])
    );
    let worse = report(run(&alternate, ECHO, &lines, &[]), 1);
    assert_eq!(worse["gate"]["reasons"], json!([{"code":"below_baseline"}]));
}

#[test]
fn interrupted_and_failed_executions_block_on_either_side() {
    let paused = ECHO.replace("edges: [{from: start, to: response}]", "  - {id: approval, type: checkpoint}\nedges: [{from: start, to: approval}, {from: approval, to: response}]");
    let broken = ECHO.replace("edges: [{from: start, to: response}]", "  - {id: broken, type: transform, config: {script: 'throw 42;'}}\nedges: [{from: start, to: broken}, {from: broken, to: response}]");
    let partial = ECHO.replace(
        "from: start, to: response",
        "from: start, to: response, condition: 'start.payload == 99'",
    );
    for (yaml, status) in [
        (&paused, "Paused"),
        (&broken, "Error"),
        (&partial, "Partial"),
    ] {
        let result = report(run(yaml, ECHO, ONE_CASE, &[]), 1);
        assert_eq!(
            result["gate"]["reasons"],
            json!([{"code":"incomplete_run","case_id":"one","side":"baseline","status":status}])
        );
        assert_eq!(
            result["cases"][0]["fields"][0]["baseline"]["state"],
            "run_failed"
        );
    }
    let result = report(run(ECHO, &broken, ONE_CASE, &[]), 1);
    assert_eq!(result["cases"][0]["candidate_status"], "Error");
    assert_eq!(result["gate"]["reasons"][0]["side"], "candidate");
}

#[test]
fn all_inputs_are_validated_before_either_workflow_runs() {
    let mut invalid = vec![
        ("".to_string(), "no cases"),
        (format!("{ONE_CASE}\n{ONE_CASE}"), "line 2"),
        (
            ONE_CASE.replace("\"expected\"", "\"unexpected\""),
            "unknown field",
        ),
        (
            ONE_CASE.replace("\"expected\":1", "\"critical\":true"),
            "missing field",
        ),
        (ONE_CASE.replace("/data", "/bad~"), "invalid or duplicate"),
        (ONE_CASE.replace("/data", "data"), "invalid or duplicate"),
        (
            r#"{"id":"empty","input":{},"checks":[]}"#.to_string(),
            "at least one",
        ),
    ];
    let mut duplicate: Value = serde_json::from_str(ONE_CASE).unwrap();
    duplicate["checks"] = json!([{"path":"","expected":{}},{"path":"","expected":{}}]);
    invalid.push((duplicate.to_string(), "duplicate JSON pointer"));
    for (lines, expected_message) in invalid {
        let output = run(ECHO, ECHO, &lines, &[]);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected_message));
    }
    for output in [
        run(ECHO, "bad yaml", ONE_CASE, &[]),
        run(ECHO, ECHO, ONE_CASE, &["--min-pass-percent", "101"]),
    ] {
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn report_file_remains_machine_readable_when_transforms_print() {
    let noisy = ECHO.replace("edges: [{from: start, to: response}]", "  - {id: log, type: transform, config: {script: 'print(42);'}}\nedges: [{from: start, to: log}, {from: log, to: response}]");
    let dir = tempdir().unwrap();
    let path = dir.path().join("report.json");
    let options = ["--report", path.to_str().unwrap()];
    let output = run(&noisy, &noisy, ONE_CASE, &options);
    assert_eq!(output.status.code(), Some(0));
    let result: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(result["gate"]["passed"], true);
    assert_eq!(run(ECHO, ECHO, ONE_CASE, &options).status.code(), Some(2));
}
