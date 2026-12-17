use super::{
    execute_subgraph, generate_action_short_id, ActionExecution, ActionStatus, SupervisorState,
    TodoItem,
};
use crate::engine::ExecutionConfig;
use crate::error::EngineError;
use crate::schema::{ExitReason, NodeConfig};
use futures::future::join_all;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

/// Planner order is the tie-breaker for dispatch and downstream action IDs.
pub(super) struct ActionPlan {
    children: Vec<Vec<usize>>,
    remaining: Vec<usize>,
    ready: BTreeSet<usize>,
    pub(super) blocked: BTreeSet<usize>,
}

impl ActionPlan {
    pub(super) fn new(todos: &[TodoItem]) -> Result<Self, EngineError> {
        let mut ids = HashMap::new();
        for (i, todo) in todos.iter().enumerate() {
            if todo.action_id.trim().is_empty()
                || todo.action_called.trim().is_empty()
                || !(todo.action_detail.is_null() || todo.action_detail.is_object())
                || ids.insert(&todo.action_id, i).is_some()
            {
                return Err(EngineError::SupervisorPlannerFailed);
            }
        }

        let mut children = vec![Vec::new(); todos.len()];
        let mut remaining = Vec::with_capacity(todos.len());
        let mut ready = BTreeSet::new();
        for (i, todo) in todos.iter().enumerate() {
            remaining.push(todo.action_prerequest.len());
            if todo.action_prerequest.is_empty() {
                ready.insert(i);
            }
            for parent in &todo.action_prerequest {
                let &index = ids.get(parent).ok_or_else(|| {
                    EngineError::NodeExecutionFailed(format!(
                        "Supervisor action '{}' requires unknown action '{}'",
                        todo.action_id, parent
                    ))
                })?;
                children[index].push(i);
            }
        }

        // Check the entire graph before starting even independent side effects.
        let mut counts = remaining.clone();
        let mut queue: Vec<_> = ready.iter().copied().collect();
        let mut visited = 0;
        while let Some(i) = queue.pop() {
            visited += 1;
            for &child in &children[i] {
                counts[child] -= 1;
                if counts[child] == 0 {
                    queue.push(child);
                }
            }
        }
        if visited != todos.len() {
            return Err(EngineError::NodeExecutionFailed(
                "Cycle in Supervisor action dependencies".into(),
            ));
        }
        Ok(Self {
            children,
            remaining,
            ready,
            blocked: BTreeSet::new(),
        })
    }

    fn complete(&mut self, index: usize, success: bool) {
        if success {
            for &child in &self.children[index] {
                self.remaining[child] -= 1;
                if self.remaining[child] == 0 {
                    self.ready.insert(child);
                }
            }
        } else {
            // Leave the failed prerequisite outstanding, even if all other
            // parents succeed. Report transitive descendants exactly once.
            let mut queue = vec![index];
            while let Some(i) = queue.pop() {
                for &child in &self.children[i] {
                    if self.blocked.insert(child) {
                        queue.push(child);
                    }
                }
            }
        }
    }

    pub(super) async fn run(
        &mut self,
        todos: &[TodoItem],
        tools: &HashMap<&str, &str>,
        settings: &NodeConfig,
        config: &ExecutionConfig,
        deadline: Instant,
        state: &mut SupervisorState,
    ) -> ExitReason {
        let parallel = settings.parallel.unwrap_or(false);
        let concurrency = settings.max_concurrency.unwrap_or(5).max(1) as usize;
        while !self.ready.is_empty() {
            if state.iteration >= settings.max_iterations.unwrap_or(10) {
                return ExitReason::MaxIterations;
            }
            if settings.fail_on_tool_count == Some(0) {
                return ExitReason::ToolFailures;
            }
            // One scheduling round includes all actions ready at its start.
            // Newly unblocked children enter the next round.
            let round: Vec<_> = if parallel {
                std::mem::take(&mut self.ready).into_iter().collect()
            } else {
                self.ready.pop_first().into_iter().collect()
            };
            for (batch_no, batch) in round.chunks(concurrency).enumerate() {
                if Instant::now() >= deadline {
                    return ExitReason::Timeout;
                }
                if batch_no == 0 {
                    state.iteration += 1;
                }
                // join_all polls the batch concurrently but preserves input
                // order. Dropping this future also drops every unfinished tool.
                let actions = join_all(batch.iter().enumerate().map(|(offset, &index)| {
                    let todo = &todos[index];
                    execute_action(
                        todo,
                        tools[todo.action_called.as_str()],
                        config,
                        deadline,
                        settings.max_retry_per_tool.unwrap_or(3),
                        state.iteration,
                        state.actions.len() + offset,
                    )
                }))
                .await;
                for (&index, action) in batch.iter().zip(actions) {
                    self.complete(index, action.status == ActionStatus::Success);
                    if let Some(outputs) = &action.outputs {
                        state.total_result_length += outputs.to_string().chars().count() as u64;
                    } else {
                        state.tool_failure_count += 1;
                    }
                    state.total_usage.add(&action.usage);
                    state.actions.push(action);
                }
                // A final batch can itself exhaust a limit.
                if Instant::now() >= deadline {
                    return ExitReason::Timeout;
                }
                if state.total_result_length > settings.max_result_length.unwrap_or(1_000_000) {
                    return ExitReason::MaxResultLength;
                }
                if settings
                    .fail_on_tool_count
                    .is_some_and(|n| state.tool_failure_count >= n)
                {
                    return ExitReason::ToolFailures;
                }
            }
        }
        // Without an explicit tolerance, finish independent work but do
        // not route a failed plan through the success handler.
        if !self.blocked.is_empty()
            || (state.tool_failure_count > 0 && settings.fail_on_tool_count.is_none())
        {
            ExitReason::ToolFailures
        } else {
            ExitReason::TodoEmpty
        }
    }
}

async fn execute_action(
    todo: &TodoItem,
    tool_ref: &str,
    config: &ExecutionConfig,
    deadline: Instant,
    max_retry: u32,
    iteration: u32,
    index: usize,
) -> ActionExecution {
    let start = Instant::now();
    let mut action = ActionExecution {
        short_id: generate_action_short_id(index),
        action_id: todo.action_id.clone(),
        iteration,
        tool_name: todo.action_called.clone(),
        tool_ref: tool_ref.to_owned(),
        inputs: todo.action_detail.clone(),
        outputs: None,
        usage: Default::default(),
        subgraph_executions: Vec::new(),
        status: ActionStatus::Error,
        error: None,
        retry_count: 0,
        timing_ms: 0,
    };
    let run = async {
        loop {
            if Instant::now() >= deadline {
                return Err(EngineError::SupervisorTimeout);
            }
            match execute_subgraph(todo, tool_ref, config).await {
                Err(err) if action.retry_count < max_retry => {
                    tracing::warn!(tool = %todo.action_called, error = %err, "Retrying Supervisor tool");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    action.retry_count += 1;
                }
                result => return result,
            }
        }
    };
    match timeout_at(deadline, run)
        .await
        .unwrap_or(Err(EngineError::SupervisorTimeout))
    {
        Ok(result) => {
            match result.outputs {
                Ok(outputs) => {
                    action.status = ActionStatus::Success;
                    action.outputs = Some(outputs);
                }
                Err(message) => action.error = Some(message),
            }
            action.usage = result.usage;
            action.subgraph_executions = result.executions;
        }
        Err(err) => action.error = Some(err.to_string()),
    }
    action.timing_ms = start.elapsed().as_millis() as u64;
    action
}
