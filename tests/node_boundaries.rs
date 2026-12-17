//! Offline YAML contracts for built-in nodes and the registered workflow node.

use riceprompt_engine::{Engine, EngineError, ExecutionStatus};
use serde_json::json;

const ITERATOR: &str = r#"
name: batch
nodes:
  - {id: start, type: start}
  - id: batch
    type: iterator
    config:
      items: start.values
      item_var: amount
      index_var: position
      variables: {factor: start.factor}
      subgraph: scale
      parallel: true
      max_concurrency: 2
      on_error: collect
  - id: response
    type: response
    config:
      output: {rows: batch.results, failures: batch.errors, total: batch.count, ok: batch.success_count, failed: batch.error_count}
edges:
  - {from: start, to: batch}
  - {from: batch, to: response}
subgraphs:
  scale:
    nodes:
      - {id: start, type: start}
      - id: calc
        type: transform
        config:
          variables: {amount: start.amount, factor: start.factor, position: start.position}
          script: |
            if amount < 0 { throw "negative amount"; }
            #{ value: amount * factor, position: position }
      - {id: response, type: response, config: {output: {scaled: calc.value, index: calc.position}}}
    edges:
      - {from: start, to: calc}
      - {from: calc, to: response}
"#;

#[tokio::test]
async fn iterator_collect_keeps_successes_and_failures_in_input_order() {
    let engine = Engine::builder().build().await.unwrap();
    let input = json!({"values": [4, -1, 2, -3], "factor": 3});
    let result = engine.run_yaml(ITERATOR, input).await.unwrap();
    assert_eq!(result.status, ExecutionStatus::Success);
    let out = &result.output;
    assert_eq!(out["total"], 4);
    assert_eq!(out["ok"], 2);
    assert_eq!(out["failed"], 2);
    let rows = out["rows"].as_array().unwrap();
    let errors = out["failures"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], json!({"scaled": 12, "index": 0}));
    assert_eq!(rows[2], json!({"scaled": 6, "index": 2}));
    assert_eq!(errors.len(), 2);
    for (error, index) in errors.iter().zip([1, 3]) {
        assert_eq!(error["index"], index);
        assert_eq!(error["error"], rows[index]["_error"]);
        assert!(error["error"].as_str().unwrap().contains("negative amount"));
    }
}

#[tokio::test]
async fn iterator_defaults_to_failing_at_the_first_bad_index() {
    let engine = Engine::builder().build().await.unwrap();
    let yaml = ITERATOR
        .replace("parallel: true", "parallel: false")
        .replace("on_error: collect", "");
    let input = json!({"values": [2, -1, -2], "factor": 5});
    let error = engine.run_yaml(&yaml, input).await.unwrap_err();
    assert!(
        matches!(error, EngineError::IteratorItemFailed { index: 1, message } if message.contains("negative amount"))
    );
}

#[tokio::test]
async fn workflow_passes_only_mapped_inputs_and_renames_child_outputs() {
    let child = r#"
name: child
nodes:
  - {id: start, type: start}
  - {id: response, type: response, config: {output: {echo: start.label, hidden: start.private}}}
edges:
  - {from: start, to: response}
"#;
    let parent = r#"
name: parent
nodes:
  - {id: start, type: start}
  - id: call
    type: workflow
    config:
      workflow: child
      variables: {label: start.title}
      output: {renamed: echo, visible: hidden, absent: unknown}
  - {id: response, type: response, config: {output: {answer: call.renamed, original: start.private}}}
edges:
  - {from: start, to: call}
  - {from: call, to: response}
"#;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("child.yaml"), child).unwrap();
    let engine = Engine::builder()
        .workflows_dir(dir.path())
        .build()
        .await
        .unwrap();
    let input = json!({"title": "hello", "private": "parent only"});
    let result = engine.run_yaml(parent, input).await.unwrap();
    assert_eq!(result.status, ExecutionStatus::Success);
    assert_eq!(result.output["answer"], "hello");
    assert_eq!(result.output["original"], "parent only");
    let call = &result.executions["call"][0].outputs;
    assert_eq!(call["_status"], "Success");
    assert!(call["visible"].is_null());
    assert!(!call.contains_key("absent"));
    assert!(!call.contains_key("echo"));
}

#[tokio::test]
async fn skill_set_prefers_inline_content_and_falls_back_to_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("skill.md");
    std::fs::write(&file, "from disk").unwrap();
    let yaml = r#"
name: skills
nodes:
  - {id: start, type: start}
  - id: catalog
    type: skill_set
    config:
      skills:
        - {name: first, description: A, content: inline, content_file: FILE}
        - {name: second, description: B, content_file: FILE}
  - {id: response, type: response, config: {output: {skills: catalog.skills, count: catalog._skill_count}}}
edges:
  - {from: start, to: catalog}
  - {from: catalog, to: response}
"#.replace("FILE", &serde_json::to_string(&file).unwrap());
    let engine = Engine::builder().build().await.unwrap();
    let result = engine.run_yaml(&yaml, json!({})).await.unwrap();
    assert_eq!(result.status, ExecutionStatus::Success);
    assert_eq!(result.output["count"], 2);
    assert_eq!(result.output["skills"][0]["content"], "inline");
    assert_eq!(result.output["skills"][1]["content"], "from disk");
}

#[tokio::test]
async fn execute_reports_its_unimplemented_status() {
    let yaml = r#"
name: reserved
nodes:
  - {id: start, type: start}
  - {id: run, type: execute}
  - {id: response, type: response}
edges:
  - {from: start, to: run}
  - {from: run, to: response}
"#;
    let engine = Engine::builder().build().await.unwrap();
    let error = engine.run_yaml(yaml, json!({})).await.unwrap_err();
    assert!(
        matches!(error, EngineError::NodeExecutionFailed(message) if message.contains("execute node type not yet implemented"))
    );
}
