//! Plan once, then run a validated dependency graph of tool subgraphs.

use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::time::{timeout_at, Instant as Deadline};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::schema::{ExitReason, NodeType, StringOrArray, Template, VariableBinding, YamlNode};
use crate::state::ExecutionState;
use crate::engine::ExecutionConfig;
use crate::error::EngineError;
use crate::providers::{ChatOptions, Message};
use super::NodeExecutor;

mod scheduler;
use scheduler::ActionPlan;

/// Action status in Supervisor execution
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Pending,
    Running,
    Success,
    Error,
}

/// Token usage tracking for Supervisor
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SupervisorTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl SupervisorTokenUsage {
    pub fn add(&mut self, other: &SupervisorTokenUsage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
    }

    /// Add from LLMCallUsage (extracts only token counts)
    pub fn add_from_llm_call(&mut self, other: &LLMCallUsage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
    }
}

/// Token usage for a single LLM call (includes provider/model for cost tracking)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LLMCallUsage {
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl LLMCallUsage {
    pub fn new(provider: String, model: String, input: u64, output: u64) -> Self {
        Self {
            provider,
            model,
            input_tokens: input,
            output_tokens: output,
        }
    }
}

/// Subgraph node execution record for observability
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubgraphNodeExecution {
    pub node_id: String,
    /// Token usage with provider/model for this single LLM call
    pub usage: LLMCallUsage,
    /// Execution time in milliseconds
    pub timing_ms: u64,
    pub outputs: Value,
}

/// A single action execution record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionExecution {
    /// Short ID in dispatch order ("a", "b", ..., "aa")
    pub short_id: String,
    /// Action ID from Planner
    pub action_id: String,
    /// Which iteration this action belongs to
    pub iteration: u32,
    /// Tool name (action_called)
    pub tool_name: String,
    /// Subgraph reference ID
    pub tool_ref: String,
    /// Input parameters
    pub inputs: Value,
    /// Output results (final output from subgraph)
    pub outputs: Option<Value>,
    /// Token usage for this action (sum of all subgraph nodes)
    pub usage: SupervisorTokenUsage,
    /// Detailed execution of each subgraph node
    pub subgraph_executions: Vec<SubgraphNodeExecution>,
    /// Execution status
    pub status: ActionStatus,
    /// Error message if failed
    pub error: Option<String>,
    /// Retry count
    pub retry_count: u32,
    /// Execution time in milliseconds
    pub timing_ms: u64,
}

/// Todo item from Planner
#[derive(Debug, Clone, Deserialize)]
pub struct TodoItem {
    pub action_id: String,
    pub action_called: String,
    #[serde(default, deserialize_with = "parse_prerequisites")]
    pub action_prerequest: Vec<String>,
    #[serde(default)]
    pub action_detail: Value,
    #[serde(default)]
    #[allow(dead_code)]
    pub action_layer: String,
}

/// Supervisor execution state
pub struct SupervisorState {
    pub iteration: u32,
    pub total_result_length: u64,
    pub tool_failure_count: u32,
    pub actions: Vec<ActionExecution>,
    pub blocked: Vec<String>,
    /// Token usage from Planner call (includes provider/model)
    pub planner_usage: LLMCallUsage,
    /// Planner execution time in milliseconds
    pub planner_timing_ms: u64,
    /// Total token usage (Planner + all actions) - aggregated without provider/model
    pub total_usage: SupervisorTokenUsage,
}

impl SupervisorState {
    pub fn new() -> Self {
        Self {
            iteration: 0,
            total_result_length: 0,
            tool_failure_count: 0,
            actions: Vec::new(),
            blocked: Vec::new(),
            planner_usage: LLMCallUsage::default(),
            planner_timing_ms: 0,
            total_usage: SupervisorTokenUsage::default(),
        }
    }
}

/// Task result summary
#[derive(Debug, Clone, Serialize)]
pub struct TaskResult {
    pub summary: String,
    /// Token usage for the Planner LLM call (includes provider/model)
    pub planner_usage: LLMCallUsage,
    /// Planner execution time in milliseconds
    pub planner_timing_ms: u64,
    /// All action executions
    pub actions: Vec<ActionExecution>,
    /// Planner IDs skipped because a prerequisite failed. No action slot is consumed.
    pub blocked: Vec<String>,
    /// Statistics including token usage
    pub stats: TaskStats,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskStats {
    pub total: u32,
    pub success: u32,
    pub failed: u32,
    pub blocked: u32,
    pub iterations: u32,
    /// Total token usage across Planner + all actions
    pub token_usage: SupervisorTokenUsage,
}

/// Supervisor node executor
pub struct SupervisorExecutor;

#[async_trait]
impl NodeExecutor for SupervisorExecutor {
    async fn execute(
        &self,
        node: &YamlNode,
        state: &ExecutionState,
        config: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let node_config = &node.config;

        let timeout = Duration::from_millis(node_config.timeout.unwrap_or(300_000));
        let deadline = Deadline::now().checked_add(timeout).ok_or_else(||
            EngineError::NodeExecutionFailed("Supervisor timeout is out of range".into())
        )?;

        // Get provider and model
        let provider_id = node_config.provider.as_ref()
            .ok_or_else(|| EngineError::NodeExecutionFailed("Supervisor requires provider".into()))?;
        let model_id = node_config.model.as_ref()
            .ok_or_else(|| EngineError::NodeExecutionFailed("Supervisor requires model".into()))?;

        // Get planner template
        let template_selector = node_config.template.as_ref()
            .ok_or_else(|| EngineError::NodeExecutionFailed("Supervisor requires template".into()))?;
        // For Supervisor, we use the default template (no conditional logic)
        let template_name = template_selector.default_template();
        let template = config.templates.get(template_name)
            .ok_or_else(|| EngineError::TemplateNotFound(template_name.to_string()))?;

        let mut tool_lookup = HashMap::new();
        for tool in &node_config.tools {
            if tool_lookup.insert(tool.name.as_str(), tool.subgraph_ref.as_str()).is_some() {
                return Err(EngineError::NodeExecutionFailed(format!(
                    "Duplicate Supervisor tool name '{}'", tool.name
                )));
            }
        }

        // Build tools description for Planner prompt
        let tools_description = build_tools_description(&node_config.tools);

        // Initialize supervisor state
        let mut sup_state = SupervisorState::new();

        // Resolve user_input variable from state
        let user_input = resolve_user_input(state, &node_config.variables);

        if Deadline::now() >= deadline {
            return sup_state.into_outputs(ExitReason::Timeout);
        }
        let planner_start = Instant::now();
        let response = timeout_at(deadline, call_planner(
            config,
            provider_id,
            model_id,
            template,
            &user_input,
            "No previous results.",
            &tools_description,
        )).await;
        sup_state.planner_timing_ms = planner_start.elapsed().as_millis() as u64;
        let Ok(response) = response else {
            return sup_state.into_outputs(ExitReason::Timeout);
        };
        let (todos, planner_usage) = response?;
        sup_state.total_usage.add_from_llm_call(&planner_usage);
        sup_state.planner_usage = planner_usage;

        if Deadline::now() >= deadline {
            return sup_state.into_outputs(ExitReason::Timeout);
        }
        let mut plan = ActionPlan::new(&todos)?;
        for todo in &todos {
            let tool_ref = tool_lookup.get(todo.action_called.as_str())
                .ok_or_else(|| EngineError::SupervisorToolNotFound(todo.action_called.clone()))?;
            if !config.subgraphs.contains_key(*tool_ref) {
                return Err(EngineError::SupervisorSubgraphNotFound(tool_ref.to_string()));
            }
        }

        let exit = plan.run(&todos, &tool_lookup, node_config, config, deadline, &mut sup_state).await;
        sup_state.blocked = plan.blocked.iter().map(|&i| todos[i].action_id.clone()).collect();
        sup_state.into_outputs(exit)
    }
}

impl SupervisorState {
    fn into_outputs(self, exit_reason: ExitReason) -> Result<HashMap<String, Value>, EngineError> {
        // Build final task_result
        let success_count = self.actions.iter()
            .filter(|a| a.status == ActionStatus::Success)
            .count() as u32;
        let failed_count = self.actions.iter()
            .filter(|a| a.status == ActionStatus::Error)
            .count() as u32;

        let blocked_count = self.blocked.len() as u32;
        let task_result = TaskResult {
            summary: format!(
                "Completed {} actions ({} success, {} failed) in {} iterations",
                self.actions.len(),
                success_count,
                failed_count,
                self.iteration
            ),
            planner_usage: self.planner_usage,
            planner_timing_ms: self.planner_timing_ms,
            actions: self.actions,
            blocked: self.blocked,
            stats: TaskStats {
                total: success_count + failed_count,
                blocked: blocked_count,
                success: success_count,
                failed: failed_count,
                iterations: self.iteration,
                token_usage: self.total_usage.clone(),
            },
        };

        // Build outputs
        let mut outputs = HashMap::new();
        outputs.insert("task_result".to_string(), serde_json::to_value(&task_result)?);
        outputs.insert("exit_reason".to_string(), serde_json::to_value(exit_reason)?);

        // Add _usage for main engine token tracking
        outputs.insert("_usage".to_string(), json!({
            "input_tokens": self.total_usage.input_tokens,
            "output_tokens": self.total_usage.output_tokens,
        }));

        // Add individual action results for downstream access
        // Include failed actions with error info so downstream nodes can inspect
        for action in &task_result.actions {
            let value = if let Some(ref action_outputs) = action.outputs {
                action_outputs.clone()
            } else {
                json!({
                    "_error": true,
                    "_error_message": action.error.clone().unwrap_or_default(),
                    "_tool": action.tool_name.clone(),
                })
            };
            outputs.insert(
                format!("action_{}", action.short_id),
                value,
            );
        }

        Ok(outputs)
    }
}

/// Build tools description for Planner prompt
fn build_tools_description(tools: &[crate::schema::ToolRef]) -> String {
    let mut lines = Vec::new();
    for tool in tools {
        let desc = tool.description.as_deref().unwrap_or("No description");
        lines.push(format!("- {}: {}", tool.name, desc));
    }
    lines.join("\n")
}

/// Resolve user_input variable from state
fn resolve_user_input(state: &ExecutionState, variables: &HashMap<String, VariableBinding>) -> String {
    // Try to find user_input in variables
    if let Some(binding) = variables.get("user_input") {
        // For array bindings, use the first source that has a value
        for path in binding.sources() {
            if path.is_empty() { continue; }
            if let Some(value) = state.read(path) {
                if !value.is_null() {
                    return value_to_string(&value);
                }
            }
        }
    }
    // Fallback: try input.user_input
    if let Some(value) = state.read("input.user_input") {
        return value_to_string(&value);
    }
    "".to_string()
}

/// Call the Planner LLM to generate todos
async fn call_planner(
    config: &ExecutionConfig,
    provider_id: &str,
    model_id: &str,
    template: &Template,
    user_input: &str,
    context: &str,
    tools: &str,
) -> Result<(Vec<TodoItem>, LLMCallUsage), EngineError> {
    let provider = config.providers.get(provider_id)
        .ok_or_else(|| EngineError::ProviderNotFound(provider_id.to_string()))?;

    // Build variables for template
    let mut variables: HashMap<String, Value> = HashMap::new();
    variables.insert("user_input".to_string(), Value::String(user_input.to_string()));
    variables.insert("context".to_string(), Value::String(context.to_string()));
    variables.insert("tools".to_string(), Value::String(tools.to_string()));

    // Render prompt
    let user_prompt = render_template(&template.user_prompt, &variables);
    let system_prompt = template.system_prompt.as_ref()
        .map(|s| render_template(s, &variables));

    // Build final prompt with JSON schema hint
    let final_prompt = format!(
        "{}\n\nRespond with a JSON object containing a \"todos\" array. Each todo needs a unique string action_id, action_called matching a listed tool, and an object action_detail. Use action_prerequest for a prerequisite action ID, an array of IDs that must all succeed, or an empty string for none.",
        user_prompt
    );

    // Build messages
    let mut messages = Vec::new();
    if let Some(sys) = system_prompt {
        messages.push(Message::system(sys));
    }
    messages.push(Message::user(final_prompt));

    // Chat options
    let options = ChatOptions::new()
        .with_model(model_id)
        .with_temperature(template.config.temperature)
        .with_max_tokens(template.config.max_tokens)
        .with_json_output();

    // Make API call
    let response = provider.chat(messages, options).await?;

    // Extract token usage with provider/model for cost tracking
    let usage = LLMCallUsage::new(
        provider_id.to_string(),
        model_id.to_string(),
        response.usage.input_tokens,
        response.usage.output_tokens,
    );

    // Log planner response and usage
    tracing::debug!(
        provider = %usage.provider,
        model = %usage.model,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        response_preview = %response.content.chars().take(500).collect::<String>(),
        "Planner LLM response received"
    );

    // Parse response
    let todos = parse_planner_response(&response.content)?;
    Ok((todos, usage))
}

/// Parse Planner response to extract todos
fn parse_planner_response(content: &str) -> Result<Vec<TodoItem>, EngineError> {
    // Try to parse as JSON
    let parsed: Value = serde_json::from_str(content)
        .or_else(|_| {
            // Try robust JSON extraction (markdown, prose wrapping, brace matching)
            crate::nodes::extract_json_from_content(content)
                .and_then(|json| serde_json::from_str(&json).ok())
                .ok_or(EngineError::SupervisorPlannerFailed)
        })?;

    let items = match parsed {
        Value::Array(_) => parsed,
        Value::Object(mut obj) => obj.remove("todos").ok_or(EngineError::SupervisorPlannerFailed)?,
        _ => return Err(EngineError::SupervisorPlannerFailed),
    };
    // Reject the entire plan if any entry is malformed. Silently dropping
    // entries can turn an invalid plan into a different executable plan.
    serde_json::from_value(items).map_err(|_| EngineError::SupervisorPlannerFailed)
}

fn parse_prerequisites<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match StringOrArray::deserialize(d)? {
        StringOrArray::Single(id) if id.is_empty() => Vec::new(),
        StringOrArray::Single(id) => vec![id],
        StringOrArray::Multiple(ids) => ids,
    })
}

/// Generate action short_id like "a", "b", ..., "z", "aa", "ab", ...
fn generate_action_short_id(index: usize) -> String {
    let mut result = String::new();
    let mut n = index;
    loop {
        result.insert(0, (b'a' + (n % 26) as u8) as char);
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    result
}

/// Preserve the trace even if the subgraph returned a partial result.
struct SubgraphResult {
    outputs: Result<Value, String>,
    /// Total token usage across all nodes
    usage: SupervisorTokenUsage,
    /// Execution details for each node
    executions: Vec<SubgraphNodeExecution>,
}

async fn execute_subgraph(
    todo: &TodoItem,
    subgraph_ref: &str,
    config: &ExecutionConfig,
) -> Result<SubgraphResult, EngineError> {
    let subgraph = config.subgraphs.get(subgraph_ref)
        .ok_or_else(|| EngineError::SupervisorToolNotFound(
            format!("Subgraph '{}' not found for tool '{}'", subgraph_ref, todo.action_called)
        ))?;

    tracing::debug!(
        tool = %todo.action_called,
        subgraph = %subgraph_ref,
        action_detail = ?todo.action_detail,
        "Executing subgraph for tool"
    );

    // Build input from action_detail
    let mut input: HashMap<String, Value> = HashMap::new();
    if let Value::Object(obj) = &todo.action_detail {
        for (key, value) in obj {
            input.insert(key.clone(), value.clone());
        }
    }

    // Delegate to shared subgraph runner
    let result = super::subgraph_runner::execute(subgraph, input, config).await?;
    // These are completed runs. Retrying them could repeat side effects of
    // earlier nodes. Keep their execution records and usage for inspection.
    let outputs = if result.executions.is_empty() || result.executions.len() != subgraph.nodes.len() {
        Err(format!(
            "Supervisor tool '{}' executed {} of {} subgraph nodes",
            todo.action_called, result.executions.len(), subgraph.nodes.len()
        ))
    } else if let Some(failed) = result.executions.iter().find(|e| {
        e.outputs.get("_error") == Some(&Value::Bool(true))
            && !subgraph.nodes.iter().any(|n| n.id == e.node_id && n.node_type == NodeType::Start)
    }) {
        Err(format!(
            "Supervisor tool '{}' failed at node '{}': {}",
            todo.action_called, failed.node_id,
            failed.outputs.get("_error_message").and_then(Value::as_str).unwrap_or("tool error")
        ))
    } else if subgraph.nodes.iter().any(|n| n.node_type == NodeType::Response) {
        Ok(result.outputs)
    } else {
        // Older ToolBoxes (including TaskPlanner.yaml) end in a generate
        // node. The shared runner currently returns the first output here.
        Ok(result.executions.last().unwrap().outputs.clone())
    };

    tracing::debug!(
        subgraph = %subgraph_ref,
        total_input_tokens = result.usage.input_tokens,
        total_output_tokens = result.usage.output_tokens,
        execution_count = result.executions.len(),
        "Subgraph execution completed"
    );

    Ok(SubgraphResult {
        outputs,
        usage: result.usage,
        executions: result.executions,
    })
}


/// Render a template with variable substitution
fn render_template(template: &str, variables: &HashMap<String, Value>) -> String {
    let mut result = template.to_string();

    for (name, value) in variables {
        let pattern = format!("{{{{{}}}}}", name);
        let replacement = value_to_string(value);
        result = result.replace(&pattern, &replacement);
    }

    result
}

/// Convert a Value to string
fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => serde_json::to_string(arr).unwrap_or_default(),
        Value::Object(obj) => serde_json::to_string(obj).unwrap_or_default(),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_planner_response() {
        let json = r#"{"todos": [{"action_id": "test", "action_called": "tool1"}]}"#;
        let todos = parse_planner_response(json).unwrap();
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].action_id, "test");
    }

    #[test]
    fn test_extract_json_from_content() {
        // Markdown fence
        let content = r#"Here is the plan:
```json
{"todos": []}
```
"#;
        let json = crate::nodes::extract_json_from_content(content).unwrap();
        assert!(json.contains("todos"));

        // Prose wrapping
        let content2 = r#"Sure! Here's the result: {"answer": 42} Hope this helps!"#;
        let json2 = crate::nodes::extract_json_from_content(content2).unwrap();
        assert!(json2.contains("answer"));
    }

    #[test]
    fn test_build_tools_description() {
        let tools = vec![
            crate::schema::ToolRef {
                name: "search".to_string(),
                description: Some("Search the web".to_string()),
                subgraph_ref: "sg1".to_string(),
                parameters: None,
            },
        ];
        let desc = build_tools_description(&tools);
        assert!(desc.contains("search"));
        assert!(desc.contains("Search the web"));
    }
}

#[cfg(test)]
mod scheduling_tests;
