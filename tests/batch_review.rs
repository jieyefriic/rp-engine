//! No network, remote credentials or models. The CLI tests cross real process boundaries.
use async_trait::async_trait;
use riceprompt_engine::{
    batch::{BatchOptions, Status},
    CustomNode, Engine, EngineError, ExecutionConfig, ExecutionState, NodeConfig, PreparedWorkflow,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

const QUIZ: &str = include_str!("../examples/batch_review/grade.yaml");
const PAPERS: &str = include_str!("../examples/batch_review/submissions.jsonl");

fn cli(dir: &Path, flags: &[&str], code: i32) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_rp-batch"))
        .current_dir(dir)
        .args(["flow.yaml", "inputs.jsonl", "queue.jsonl"])
        .args(flags)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(code),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    if code == 2 {
        assert!(result.stdout.is_empty());
        return Value::Null;
    }
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn restart_in_another_process_review_and_replay_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("flow.yaml"), QUIZ).unwrap();
    fs::write(path.join("inputs.jsonl"), PAPERS).unwrap();
    let first = cli(path, &["--jobs", "2", "--limit", "2"], 1);
    assert_eq!(
        first["counts"],
        json!({"completed":1,"paused":1,"pending":1,"failed":0,"interrupted":0,"ran":2})
    );
    let rows = &first["rows"];
    assert_eq!(rows[0]["output"]["score"], 3);
    assert_eq!(
        rows[1]["review"]["request"]["questions"],
        json!([{"question":2,"submitted":"C?","expected":"C"}])
    );
    assert_eq!(rows[1]["review"]["checkpoint"], "teacher");
    assert!(!first.to_string().contains("executions"));
    let decision = json!({"id":"paper-18","ticket":rows[1]["review"]["ticket"],"review":{"additional_points":1}});
    let decision_path = path.join("decisions.jsonl");
    let review_flags = ["--decisions", "decisions.jsonl"];
    // A bad second line must prevent both the valid review and new work.
    let before = fs::read(path.join("queue.jsonl")).unwrap();
    for other in [
        decision.clone(),
        json!({"id":"paper-19","ticket":"wrong","review":{}}),
        json!({"id":"missing","ticket":"t","review":{}}),
    ] {
        fs::write(&decision_path, format!("{decision}\n{other}")).unwrap();
        cli(path, &review_flags, 2);
        assert_eq!(before, fs::read(path.join("queue.jsonl")).unwrap());
    }
    fs::write(&decision_path, decision.to_string()).unwrap();
    let second = cli(path, &review_flags, 0);
    assert_eq!(second["counts"]["ran"], 2);
    assert_eq!(second["rows"][0]["ran"], false);
    assert_eq!(
        second["rows"][1]["output"],
        json!({"id":"paper-18","reviewed":true,"score":2})
    );
    assert_eq!(second["rows"][2]["output"]["score"], 2);
    cli(path, &review_flags, 2);
    let reordered = PAPERS.lines().rev().collect::<Vec<_>>().join("\n");
    fs::write(path.join("inputs.jsonl"), reordered).unwrap();
    let replay = cli(path, &[], 0);
    assert_eq!(replay["counts"]["ran"], 0);
    assert_eq!(replay["rows"][0]["id"], "paper-19");
    assert_eq!(replay["rows"][1]["attempts"], 2);
}

#[tokio::test]
async fn preflight_rejects_changed_or_ambiguous_inputs_and_corrupt_journals() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("q");
    let engine = Engine::builder().build().await.unwrap();
    let flow = PreparedWorkflow::from_yaml(QUIZ).unwrap();
    let options = BatchOptions::default();
    for bad in [
        "",
        "{}",
        "not-json",
        r#"{"id":" "}"#,
        r#"{"id":"x","reviews":{"teacher":{}}}"#,
        "{\"id\":\"x\"}\n{\"id\":\"x\"}",
    ] {
        assert!(engine
            .run_batch(&flow, bad, "", &journal, options)
            .await
            .is_err());
        assert!(!journal.exists());
    }
    engine
        .run_batch(&flow, PAPERS, "", &journal, options)
        .await
        .unwrap();
    let original = fs::read(&journal).unwrap();
    let other = PreparedWorkflow::from_yaml(&QUIZ.replace("quiz_review", "another")).unwrap();
    assert!(engine
        .run_batch(&other, PAPERS, "", &journal, options)
        .await
        .is_err());
    assert!(engine
        .run_batch(&flow, &PAPERS.replace("C?", "D"), "", &journal, options)
        .await
        .is_err());
    assert_eq!(fs::read(&journal).unwrap(), original);
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(b"not-an-event\n")
        .unwrap();
    assert!(engine
        .run_batch(&flow, PAPERS, "", &journal, options)
        .await
        .is_err());
}

const PROBE: &str = r#"
name: probe
nodes:
  - {id: start, type: start}
  - {id: action, type: probe}
  - {id: end, type: response, config: {output: {saved: action.value}}}
edges:
  - {from: start, to: action}
  - {from: action, to: end}
"#;

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    bad_attempts: AtomicUsize,
    active: AtomicUsize,
    high: AtomicUsize,
    entered: Notify,
}

#[async_trait]
impl CustomNode for Probe {
    fn node_type(&self) -> &str {
        "probe"
    }

    async fn execute(
        &self,
        _: &NodeConfig,
        state: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let call = self.calls.fetch_add(1, SeqCst);
        let id = state.read("start.id").unwrap();
        if id == "stall" && call == 0 {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        if id == "bad" && self.bad_attempts.fetch_add(1, SeqCst) == 0 {
            return Err(EngineError::NodeExecutionFailed("internal secret".into()));
        }
        self.high
            .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
        tokio::time::sleep(Duration::from_millis(10)).await;
        self.active.fetch_sub(1, SeqCst);
        Ok(HashMap::from([("value".into(), id)]))
    }
}

async fn setup() -> (Engine, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let engine = Engine::builder()
        .register_node(probe.clone())
        .build()
        .await
        .unwrap();
    (engine, probe)
}

#[tokio::test]
async fn bounded_concurrency_isolates_errors_and_explicit_retry_skips_successes() {
    let (engine, probe) = setup().await;
    let flow = PreparedWorkflow::from_yaml(PROBE).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("queue");
    let data = r#"{"id":"bad"}
{"id":"2"}
{"id":"3"}
{"id":"4"}"#;
    let options = BatchOptions {
        jobs: 2,
        ..Default::default()
    };
    let first = engine
        .run_batch(&flow, data, "", &journal, options)
        .await
        .unwrap();
    assert_eq!((first.counts.completed, first.counts.failed), (3, 1));
    assert_eq!(first.rows[0].status, Status::Failed);
    assert_eq!(probe.high.load(SeqCst), 2);
    assert!(!fs::read_to_string(&journal)
        .unwrap()
        .contains("internal secret"));
    let next = engine
        .run_batch(&flow, data, "", &journal, options)
        .await
        .unwrap();
    assert_eq!(next.counts.ran, 0);
    let last = engine
        .run_batch(
            &flow,
            data,
            "",
            &journal,
            BatchOptions {
                retry_failed: true,
                ..options
            },
        )
        .await
        .unwrap();
    assert_eq!((last.counts.ran, last.counts.completed), (1, 4));
    assert_eq!(probe.calls.load(SeqCst), 5);
    for row in last.rows {
        assert_eq!(row.output.unwrap()["saved"], row.id);
    }
}

#[tokio::test]
async fn cancellation_is_ambiguous_and_requires_explicit_recovery_even_with_a_torn_tail() {
    let (engine, probe) = setup().await;
    let flow = PreparedWorkflow::from_yaml(PROBE).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("queue");
    let data = r#"{"id":"stall"}"#;
    let options = BatchOptions::default();
    {
        let active = engine.run_batch(&flow, data, "", &journal, options);
        tokio::pin!(active);
        tokio::select! {
            _=probe.entered.notified()=>{},
            result=&mut active=>panic!("expected an in-flight record: {result:?}"),
            _=tokio::time::sleep(Duration::from_secs(3))=>panic!("record never started"),
        }
        let error = engine
            .run_batch(&flow, data, "", &journal, options)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("lock"));
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&journal)
        .unwrap()
        .write_all(b"{\"id\":\"stall\",")
        .unwrap();
    let next = engine
        .run_batch(
            &flow,
            data,
            "",
            &journal,
            BatchOptions {
                retry_failed: true,
                ..options
            },
        )
        .await
        .unwrap();
    assert_eq!((next.counts.interrupted, next.counts.ran), (1, 0));
    let done = engine
        .run_batch(
            &flow,
            data,
            "",
            &journal,
            BatchOptions {
                retry_interrupted: true,
                ..options
            },
        )
        .await
        .unwrap();
    assert_eq!(done.counts.completed, 1);
    let replay = engine
        .run_batch(&flow, data, "", &journal, options)
        .await
        .unwrap();
    assert_eq!(replay.counts.ran, 0);
    assert_eq!(probe.calls.load(SeqCst), 2);
}

#[tokio::test]
async fn two_reviews_rotate_tickets_and_never_repeat_the_upstream_action() {
    let (engine, probe) = setup().await;
    let yaml=PROBE.replace("  - {id: end", "  - {id: first, type: checkpoint, config: {output: {item: action.value}}}\n  - {id: second, type: checkpoint, config: {output: {prior: start.reviews.first.answer}}}\n  - {id: end")
        .replace("saved: action.value","a: start.reviews.first.answer, b: start.reviews.second.answer")
        .replace("  - {from: action, to: end}","  - {from: action, to: first}\n  - {from: first, to: second}\n  - {from: second, to: end}");
    let flow = PreparedWorkflow::from_yaml(&yaml).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("queue");
    let data = r#"{"id":"x"}"#;
    let options = BatchOptions::default();
    let first = engine
        .run_batch(&flow, data, "", &journal, options)
        .await
        .unwrap();
    let ticket = &first.rows[0].review.as_ref().unwrap().ticket;
    let response = json!({"id":"x","ticket":ticket,"review":{"answer":"ok"}}).to_string();
    let second = engine
        .run_batch(&flow, data, &response, &journal, options)
        .await
        .unwrap();
    let review = second.rows[0].review.as_ref().unwrap();
    assert_eq!(review.checkpoint, "second");
    assert_eq!(review.request["prior"], "ok");
    assert_ne!(&review.ticket, ticket);
    assert!(engine
        .run_batch(&flow, data, &response, &journal, options)
        .await
        .is_err());
    let response =
        json!({"id":"x","ticket":review.ticket,"review":{"answer":"confirm"}}).to_string();
    let done = engine
        .run_batch(&flow, data, &response, &journal, options)
        .await
        .unwrap();
    let output = done.rows[0].output.as_ref().unwrap();
    assert_eq!(output["a"], "ok");
    assert_eq!(output["b"], "confirm");
    assert_eq!(probe.calls.load(SeqCst), 1);
}

#[tokio::test]
async fn invalid_review_cannot_award_extra_points_and_retry_stays_at_the_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("q");
    let engine = Engine::builder().build().await.unwrap();
    let flow = PreparedWorkflow::from_yaml(QUIZ).unwrap();
    let options = BatchOptions::default();
    let first = engine
        .run_batch(&flow, PAPERS, "", &journal, options)
        .await
        .unwrap();
    let ticket = &first.rows[1].review.as_ref().unwrap().ticket;
    let answer = |points| {
        json!({"id":"paper-18","ticket":ticket,"review":{"additional_points":points}}).to_string()
    };
    let failed = engine
        .run_batch(&flow, PAPERS, &answer(9), &journal, options)
        .await
        .unwrap();
    assert_eq!(failed.counts.failed, 1);
    assert!(failed.rows[1].output.is_none());
    assert_eq!(failed.rows[1].review.as_ref().unwrap().ticket, *ticket);
    let retry = BatchOptions {
        retry_failed: true,
        ..options
    };
    let noop = engine
        .run_batch(&flow, PAPERS, "", &journal, retry)
        .await
        .unwrap();
    assert_eq!(noop.counts.ran, 0);
    let result = engine
        .run_batch(&flow, PAPERS, &answer(0), &journal, retry)
        .await
        .unwrap();
    assert_eq!(result.rows[1].output.as_ref().unwrap()["score"], 1);
    assert_eq!(result.counts.ran, 1);
}

#[tokio::test]
async fn invalid_input_partial_and_timeout_are_distinct_from_completion() {
    use riceprompt_engine::batch::Failure;
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, _probe) = setup().await;
    let flow = PreparedWorkflow::from_yaml(QUIZ).unwrap();
    let data = format!("{PAPERS}{{\"id\":\"missing\"}}\n");
    let options = BatchOptions::default();
    let result = engine
        .run_batch(&flow, &data, "", dir.path().join("mixed"), options)
        .await
        .unwrap();
    assert_eq!(result.rows[3].failure, Some(Failure::InvalidInput));
    assert_eq!(result.counts.completed, 2);
    let partial = PreparedWorkflow::from_yaml(&PROBE.replace(
        "type: probe",
        "type: probe, config: {variables: {required: start.absent}}",
    ))
    .unwrap();
    let result = engine
        .run_batch(
            &partial,
            r#"{"id":"missing"}"#,
            "",
            dir.path().join("partial"),
            options,
        )
        .await
        .unwrap();
    assert_eq!(result.rows[0].failure, Some(Failure::Partial));
    engine.set_timeout(Duration::from_millis(90));
    let result = engine
        .run_batch(
            &PreparedWorkflow::from_yaml(PROBE).unwrap(),
            r#"{"id":"stall"}"#,
            "",
            dir.path().join("slow"),
            options,
        )
        .await
        .unwrap();
    assert_eq!(result.rows[0].failure, Some(Failure::Timeout));
}
