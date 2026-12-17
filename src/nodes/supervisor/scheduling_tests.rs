//! Exercise real YAML, the planner, tool subgraphs and exit edges without a network.
use crate::engine::execute_workflow;
use crate::error::ProviderError;
use crate::providers::{
    ChatOptions, ChatResponse, LLMProvider, Message, StreamCallback, StreamResponse, TokenUsage,
};
use crate::{EngineError, ExecutionConfig, ExecutionResult, ExecutionStatus, PreparedWorkflow};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};
use std::time::Duration;

const YAML: &str = r#"
version: "1.0"
name: supervisor_test
nodes:
  - {id: start, type: start}
  - id: agent
    type: supervisor
    config:
      provider: mock
      model: planner
      template: prompt
      max_retry_per_tool: 0
      tools:
        - {name: ok, ref: worker}
        - {name: fail, ref: broken}
        - {name: hang, ref: waiting}
        - {name: echo, ref: identity}
        - {name: stuck, ref: incomplete}
  - {id: done, type: response}
  - {id: failed, type: response}
  - {id: fallback, type: response}
  - {id: ordinary, type: response}
edges:
  - {from: start, to: agent}
  - {from: agent, to: done, exit_reason: todo_empty}
  - {from: agent, to: failed, exit_reason: tool_failures}
  - {from: agent, to: fallback, exit_reason: default}
  - {from: agent, to: ordinary}
templates:
  prompt: {user_prompt: "test"}
subgraphs:
  worker:
    nodes:
      - {id: call, type: generate, config: {provider: mock, model: worker, template: prompt}}
    edges: []
  broken:
    nodes:
      - {id: call, type: generate, config: {provider: mock, model: fail, template: prompt}}
    edges: []
  waiting:
    nodes:
      - {id: call, type: generate, config: {provider: mock, model: hang, template: prompt}}
    edges: []
  identity:
    nodes: [{id: echo, type: start}]
    edges: []
  incomplete:
    nodes:
      - {id: first, type: generate, config: {provider: mock, model: worker, template: prompt}}
      - {id: stuck, type: response, config: {variables: {x: missing.value}}}
    edges: [{from: first, to: stuck}]
"#;

#[derive(Default)]
struct Model {
    plan: Value,
    calls: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
}

#[async_trait::async_trait]
impl LLMProvider for Model {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "planner"
    }

    async fn chat(
        &self,
        _: Vec<Message>,
        options: ChatOptions,
    ) -> Result<ChatResponse, ProviderError> {
        let model = options.model.unwrap();
        let content = if model == "planner" {
            if self.plan.is_null() {
                return std::future::pending().await;
            }
            self.plan.to_string()
        } else {
            let index = self.calls.fetch_add(1, SeqCst);
            self.peak
                .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
            // Let siblings enter, then make the first call finish last.
            tokio::task::yield_now().await;
            if index == 0 {
                tokio::task::yield_now().await;
            }
            self.active.fetch_sub(1, SeqCst);
            match model.as_str() {
                "fail" => return Err(ProviderError::RequestFailed("test failure".into())),
                "hang" => return std::future::pending().await,
                _ => index.to_string(),
            }
        };
        Ok(ChatResponse {
            content,
            model,
            raw: Value::Null,
            thinking: None,
            tool_calls: None,
            usage: TokenUsage {
                input_tokens: 2,
                output_tokens: 1,
                total_tokens: 3,
                ..Default::default()
            },
        })
    }

    async fn stream(
        &self,
        _: Vec<Message>,
        _: ChatOptions,
        _: StreamCallback,
    ) -> Result<StreamResponse, ProviderError> {
        unreachable!()
    }
}

fn model(plan: Value) -> Arc<Model> {
    Arc::new(Model {
        plan,
        ..Default::default()
    })
}

async fn run(
    mock: &Arc<Model>,
    configure: impl FnOnce(&mut PreparedWorkflow),
) -> Result<ExecutionResult, EngineError> {
    let mut workflow = PreparedWorkflow::from_yaml(YAML).unwrap();
    configure(&mut workflow);
    let mut config = ExecutionConfig::default().with_timeout(Duration::from_secs(2));
    config.providers.register("mock", mock.clone());
    execute_workflow(&workflow, Default::default(), config, None).await
}

fn assert_route(result: &ExecutionResult, expected: &str) {
    assert_eq!(
        result.status,
        ExecutionStatus::Success,
        "{:?}",
        result.error
    );
    for id in ["done", "failed", "fallback", "ordinary"] {
        assert_eq!(
            result.executions.contains_key(id),
            id == expected,
            "wrong route at {id}"
        );
    }
}

#[tokio::test]
async fn invalid_plans_never_run_even_an_independent_tool() {
    for invalid in [
        json!([{"action_id":"bad"}]),
        json!([{"action_id":"b","action_called":"unknown"}]),
        json!([{"action_id":"b","action_called":"ok","action_detail":"not an object"}]),
        json!([{"action_id":" ","action_called":"ok"}]),
        json!([{"action_id":"first","action_called":"ok"}]),
        json!([{"action_id":"b","action_called":"ok","action_prerequest":"missing"}]),
        json!([{"action_id":"b","action_called":"ok","action_prerequest":"b"}]),
        json!([{"action_id":"b","action_called":"ok","action_prerequest":"c"},
               {"action_id":"c","action_called":"ok","action_prerequest":"b"}]),
    ] {
        let mut plan = vec![json!({"action_id":"first","action_called":"ok"})];
        plan.extend(invalid.as_array().unwrap().clone());
        let mock = model(json!(plan));
        let result = run(&mock, |_| {}).await;
        assert_eq!(mock.calls.load(SeqCst), 0, "ran invalid plan {invalid}");
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn failure_blocks_descendants_only() {
    let mock = model(json!({"todos":[
        {"action_id":"a","action_called":"fail"},
        {"action_id":"b","action_called":"ok","action_prerequest":"a"},
        {"action_id":"c","action_called":"ok","action_prerequest":"b"},
        {"action_id":"d","action_called":"ok","action_prerequest":""}
    ]}));
    let result = run(&mock, |_| {}).await.unwrap();
    assert_eq!(mock.calls.load(SeqCst), 2);
    let out = &result.executions["agent"][0].outputs;
    assert_eq!(out["exit_reason"], "tool_failures");
    assert_eq!(out["task_result"]["stats"]["failed"], 1);
    assert_eq!(out["task_result"]["stats"]["success"], 1);
    assert_eq!(out["task_result"]["blocked"], json!(["b", "c"]));
    assert_eq!(out["action_a"]["_error"], true);
    assert_eq!(out["action_b"]["output"], "1");
    assert_route(&result, "failed");
}

#[tokio::test]
async fn parallel_tools_are_bounded_and_commit_in_ready_order() {
    let mock = model(json!([
        {"action_id":"a","action_called":"ok"},
        {"action_id":"b","action_called":"ok"},
        {"action_id":"c","action_called":"ok"}
    ]));
    let result = run(&mock, |wf| {
        let config = &mut wf.nodes[1].config;
        config.parallel = Some(true);
        config.max_concurrency = Some(2);
        config.max_iterations = Some(1);
    })
    .await
    .unwrap();
    assert_eq!(mock.peak.load(SeqCst), 2);
    let out = &result.executions["agent"][0].outputs;
    assert_eq!(out["action_a"]["output"], "0");
    assert_eq!(out["action_b"]["output"], "1");
    assert_eq!(out["action_c"]["output"], "2");
    assert_eq!(out["_usage"]["input_tokens"], 8);
    assert_eq!(out["task_result"]["stats"]["iterations"], 1);
    assert_route(&result, "done");
}

#[tokio::test]
async fn fan_in_waits_for_both_dependencies() {
    let mock = model(json!([
        {"action_id":"join","action_called":"ok","action_prerequest":["a","b"]},
        {"action_id":"b","action_called":"ok","action_prerequest":"a"},
        {"action_id":"a","action_called":"ok"}
    ]));
    let result = run(&mock, |wf| wf.nodes[1].config.parallel = Some(true))
        .await
        .unwrap();
    let task = &result.executions["agent"][0].outputs["task_result"];
    assert_eq!(task["actions"][2]["action_id"], "join");
    assert_eq!(task["stats"]["iterations"], 3);
    assert_route(&result, "done");
}

#[tokio::test]
async fn final_failure_and_stalled_subgraph_trigger_threshold() {
    for tool in ["fail", "stuck"] {
        let mock = model(json!([{"action_id":"a","action_called":tool}]));
        let result = run(&mock, |wf| wf.nodes[1].config.fail_on_tool_count = Some(1))
            .await
            .unwrap();
        let out = &result.executions["agent"][0].outputs;
        assert_eq!(out["exit_reason"], "tool_failures");
        assert_eq!(out["task_result"]["stats"]["failed"], 1);
        assert_route(&result, "failed");
    }
}

#[tokio::test]
async fn final_output_limit_counts_characters() {
    let mock =
        model(json!([{"action_id":"a","action_called":"echo","action_detail":{"x":"中文"}}]));
    for (limit, reason) in [(9, "max_result_length"), (10, "todo_empty")] {
        let result = run(&mock, |wf| {
            wf.nodes[1].config.max_result_length = Some(limit)
        })
        .await
        .unwrap();
        assert_eq!(result.executions["agent"][0].outputs["exit_reason"], reason);
    }
}

#[tokio::test]
async fn exit_edges_are_exclusive_and_allow_shared_targets() {
    let mock = model(json!([]));
    let result = run(&mock, |wf| {
        let mut sibling = wf.edges[2].clone();
        sibling.to = "done".into();
        wf.edges.push(sibling);
    })
    .await
    .unwrap();
    assert_route(&result, "done");
    let result = run(&mock, |wf| {
        wf.edges
            .retain(|e| e.exit_reason.is_none() || e.to == "failed");
        wf.nodes.retain(|n| n.id != "done" && n.id != "fallback");
        let mut error = wf.edges[1].clone();
        error.exit_reason = None;
        error.on_error = true;
        wf.edges.push(error);
    })
    .await
    .unwrap();
    assert_route(&result, "ordinary");
}

#[tokio::test]
async fn iteration_limit_does_not_count_a_phantom_round() {
    let mock = model(
        json!([{"action_id":"a","action_called":"ok"},{"action_id":"b","action_called":"ok"}]),
    );
    let result = run(&mock, |wf| wf.nodes[1].config.max_iterations = Some(1))
        .await
        .unwrap();
    assert_eq!(mock.calls.load(SeqCst), 1);
    assert_eq!(
        result.executions["agent"][0].outputs["task_result"]["stats"]["iterations"],
        1
    );
    assert_route(&result, "fallback");
}

#[tokio::test]
async fn local_deadline_covers_planning_and_in_flight_tools() {
    for plan in [
        Value::Null,
        json!([{"action_id":"a","action_called":"hang"}]),
    ] {
        let result = run(&model(plan), |wf| wf.nodes[1].config.timeout = Some(40))
            .await
            .unwrap();
        assert_route(&result, "fallback");
        assert_eq!(
            result.executions["agent"][0].outputs["exit_reason"],
            "timeout"
        );
    }
}

#[tokio::test]
async fn incomplete_tool_preserves_usage_and_is_not_replayed() {
    let mock = model(json!([{"action_id":"a","action_called":"stuck"}]));
    let result = run(&mock, |wf| wf.nodes[1].config.max_retry_per_tool = Some(3))
        .await
        .unwrap();
    assert_eq!(mock.calls.load(SeqCst), 1);
    let out = &result.executions["agent"][0].outputs;
    assert_eq!(out["_usage"]["input_tokens"], 4);
    let action = &out["task_result"]["actions"][0];
    assert_eq!(action["subgraph_executions"][0]["node_id"], "first");
    assert_eq!(action["retry_count"], 0);
    assert_route(&result, "failed");
}

#[tokio::test]
async fn toolbox_without_response_returns_the_last_step() {
    let mock = model(json!([{"action_id":"a","action_called":"ok"}]));
    let result = run(&mock, |wf| {
        let sg = wf.subgraphs.get_mut("worker").unwrap();
        let mut second = sg.nodes[0].clone();
        second.id = "second".into();
        sg.nodes.push(second);
        sg.edges.push(crate::YamlEdge::new("call", "second"));
    })
    .await
    .unwrap();
    assert_eq!(
        result.executions["agent"][0].outputs["action_a"]["output"],
        "1"
    );
}

#[tokio::test]
async fn parallel_failure_threshold_stops_before_the_next_batch() {
    let mock = model(json!([
        {"action_id":"a","action_called":"fail"},
        {"action_id":"b","action_called":"ok"},
        {"action_id":"c","action_called":"ok"}
    ]));
    let result = run(&mock, |wf| {
        let config = &mut wf.nodes[1].config;
        config.parallel = Some(true);
        config.max_concurrency = Some(2);
        config.fail_on_tool_count = Some(1);
    })
    .await
    .unwrap();
    assert_eq!(mock.calls.load(SeqCst), 2);
    assert_eq!(
        result.executions["agent"][0].outputs["task_result"]["stats"]["success"],
        1
    );
    assert_route(&result, "failed");
}

#[tokio::test]
async fn failure_tolerance_and_retries_are_explicit() {
    let mock = model(json!([{"action_id":"a","action_called":"fail"}]));
    let result = run(&mock, |wf| {
        wf.nodes[1].config.max_retry_per_tool = Some(1);
        wf.nodes[1].config.fail_on_tool_count = Some(2);
    })
    .await
    .unwrap();
    assert_eq!(mock.calls.load(SeqCst), 2);
    assert_eq!(
        result.executions["agent"][0].outputs["task_result"]["actions"][0]["retry_count"],
        1
    );
    assert_route(&result, "done");
    let result = run(&mock, |_| {}).await.unwrap();
    assert_route(&result, "failed");
}

#[tokio::test]
async fn malformed_plan_routes_through_node_error_handling_only() {
    let mock = model(json!([{"action_id":"bad"}]));
    let result = run(&mock, |wf| {
        wf.nodes[1].config.error_handling =
            Some(serde_json::from_value(json!({"on_exhausted":"continue"})).unwrap());
        let mut error = crate::YamlEdge::new("agent", "failed");
        error.on_error = true;
        wf.edges.push(error);
        wf.edges.push(crate::YamlEdge::new("agent", "failed"));
    })
    .await
    .unwrap();
    assert_eq!(result.executions["agent"][0].outputs["_error"], true);
    assert_route(&result, "failed");
}
