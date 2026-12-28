//! Journaled execution of independent workflow inputs. See docs/BATCH.md.
mod journal;

use crate::{
    CheckpointState, Engine, EngineError, ExecutionResult, ExecutionStatus, PreparedWorkflow,
    ResumeParams,
};
use futures::{stream::FuturesUnordered, StreamExt};
use journal::Journal;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error("{0}")]
    Invalid(String),
    #[error("batch journal: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid journal event at line {0}")]
    Corrupt(usize),
}

use BatchError::Invalid;
type Result<T> = std::result::Result<T, BatchError>;

/// Retries are explicit because even a failed call can have external effects.
#[derive(Clone, Copy)]
pub struct BatchOptions {
    pub jobs: usize,
    /// Number of never-started records to admit, independent of reviews and retries.
    pub limit: Option<usize>,
    pub retry_failed: bool,
    pub retry_interrupted: bool,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            jobs: 1,
            limit: None,
            retry_failed: false,
            retry_interrupted: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Interrupted,
    Paused,
    Failed,
    Completed,
}

/// A bounded reason code. Provider and script errors can include private data.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    InvalidInput,
    NodeError,
    ExecutionError,
    Timeout,
    Partial,
    InvalidCheckpoint,
}

#[derive(Debug, Serialize)]
pub struct ReviewRequest {
    pub checkpoint: String,
    pub ticket: String,
    pub request: HashMap<String, Value>,
}

#[derive(Debug, Serialize)]
pub struct Row {
    pub id: String,
    pub status: Status,
    pub attempts: usize,
    pub ran: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<HashMap<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

#[derive(Default, Debug, Serialize)]
pub struct Counts {
    pub completed: usize,
    pub paused: usize,
    pub failed: usize,
    pub interrupted: usize,
    pub pending: usize,
    pub ran: usize,
}

#[derive(Debug, Serialize)]
pub struct BatchReport {
    pub counts: Counts,
    pub rows: Vec<Row>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    id: String,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    id: String,
    ticket: String,
    review: Map<String, Value>,
}

fn lines<'a, T: DeserializeOwned>(
    text: &'a str,
    name: &'static str,
) -> impl Iterator<Item = Result<T>> + 'a {
    text.lines()
        .enumerate()
        .filter(|(_, s)| !s.trim().is_empty())
        .map(move |(i, s)| {
            serde_json::from_str(s)
                .map_err(|_| Invalid(format!("invalid {name} at line {}", i + 1)))
        })
}

struct Hold {
    ticket: String,
    state: Box<CheckpointState>,
}

struct Item {
    status: Status,
    attempts: usize,
    hold: Option<Hold>,
    failure: Option<Failure>,
    output: Option<HashMap<String, Value>>,
    decision: Option<Map<String, Value>>,
    ran: bool,
}

impl Default for Item {
    fn default() -> Self {
        Self {
            status: Status::Pending,
            attempts: 0,
            hold: None,
            failure: None,
            output: None,
            decision: None,
            ran: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Started,
    Completed {
        output: HashMap<String, Value>,
    },
    Paused {
        ticket: String,
        state: Box<CheckpointState>,
    },
    Failed {
        reason: Failure,
    },
}

impl Event {
    fn outcome(result: std::result::Result<ExecutionResult, EngineError>) -> Self {
        let reason = match result {
            Err(EngineError::MissingField(_)) => Failure::InvalidInput,
            Err(EngineError::NodeExecutionFailed(_)) => Failure::NodeError,
            Err(_) => Failure::ExecutionError,
            Ok(run) => match run.status {
                ExecutionStatus::Success => return Self::Completed { output: run.output },
                ExecutionStatus::Paused => {
                    if let Some(state) = run
                        .checkpoint_state
                        .filter(|s| !s.pending_checkpoints.is_empty())
                    {
                        return Self::Paused {
                            ticket: Uuid::new_v4().to_string(),
                            state: Box::new(state),
                        };
                    }
                    Failure::InvalidCheckpoint
                }
                ExecutionStatus::Partial => Failure::Partial,
                ExecutionStatus::Timeout => Failure::Timeout,
                ExecutionStatus::Error => Failure::ExecutionError,
            },
        };
        Self::Failed { reason }
    }
}

impl Item {
    // One transition function for both replay and live execution. Keep the
    // previous checkpoint until a durable new checkpoint or completion.
    fn apply(&mut self, event: Event, line: usize) -> Result<()> {
        match event {
            Event::Started if self.status != Status::Completed => {
                self.attempts += 1;
                self.status = Status::Interrupted;
                self.failure = None;
            }
            Event::Started => return Err(BatchError::Corrupt(line)),
            _ if self.status != Status::Interrupted => return Err(BatchError::Corrupt(line)),
            Event::Completed { output } => {
                self.status = Status::Completed;
                self.hold = None;
                self.output = Some(output);
            }
            Event::Paused { ticket, state } => {
                if ticket.is_empty() || state.pending_checkpoints.is_empty() {
                    return Err(BatchError::Corrupt(line));
                }
                self.hold = Some(Hold { ticket, state });
                self.status = Status::Paused;
            }
            Event::Failed { reason } => {
                self.failure = Some(reason);
                self.status = Status::Failed;
            }
        }
        Ok(())
    }

    fn eligible(&self, options: BatchOptions) -> bool {
        match self.status {
            Status::Failed => options.retry_failed,
            Status::Interrupted => options.retry_interrupted,
            Status::Pending | Status::Paused => true,
            Status::Completed => false,
        }
    }

    fn into_row(self, id: String, counts: &mut Counts) -> Row {
        match self.status {
            Status::Pending => counts.pending += 1,
            Status::Completed => counts.completed += 1,
            Status::Failed => counts.failed += 1,
            Status::Paused => counts.paused += 1,
            Status::Interrupted => counts.interrupted += 1,
        }
        counts.ran += usize::from(self.ran);
        let review = self.hold.map(|hold| ReviewRequest {
            checkpoint: hold.state.pending_checkpoints[0].clone(),
            ticket: hold.ticket,
            request: hold.state.checkpoint_output,
        });
        Row {
            id,
            status: self.status,
            attempts: self.attempts,
            ran: self.ran,
            output: self.output,
            failure: self.failure,
            review,
        }
    }
}

async fn execute(
    engine: &Engine,
    workflow: &PreparedWorkflow,
    record: Record,
    resume: Option<(CheckpointState, Map<String, Value>)>,
) -> (String, Event) {
    let mut fields = record.fields;
    let result = if let Some((checkpoint_state, decision)) = resume {
        let resume_from = checkpoint_state.pending_checkpoints[0].clone();
        let mut reviews = checkpoint_state
            .input
            .get("reviews")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        reviews.insert(resume_from.clone(), Value::Object(decision));
        engine
            .resume_prepared(
                workflow,
                ResumeParams {
                    checkpoint_state,
                    resume_from,
                },
                json!({"reviews":reviews}),
            )
            .await
    } else {
        fields.insert("id".into(), Value::String(record.id.clone()));
        engine.run_prepared(workflow, Value::Object(fields)).await
    };
    (record.id, Event::outcome(result))
}

impl Engine {
    /// Run a fixed JSONL dataset or continue its journal. Each input is a
    /// workflow input object with a unique string `id`. Decisions acknowledge
    /// one specific pause and can only supply `input.reviews.<checkpoint>`.
    pub async fn run_batch(
        &self,
        workflow: &PreparedWorkflow,
        records: &str,
        decisions: &str,
        journal: impl AsRef<Path>,
        options: BatchOptions,
    ) -> Result<BatchReport> {
        if options.jobs == 0 {
            return Err(Invalid("jobs must be positive".into()));
        }
        workflow
            .validate()
            .map_err(|_| Invalid("invalid batch workflow".into()))?;
        let mut items = HashMap::new();
        let mut inputs = BTreeMap::new();
        let mut order = Vec::new();
        for record in lines::<Record>(records, "record") {
            let record = record?;
            if record.id.trim().is_empty() || record.fields.contains_key("reviews") {
                return Err(Invalid(
                    "records require a nonblank id and must omit reserved field 'reviews'".into(),
                ));
            }
            let id = record.id.clone();
            if inputs.insert(id.clone(), record).is_some() {
                return Err(Invalid("duplicate record id".into()));
            }
            items.insert(id.clone(), Item::default());
            order.push(id);
        }
        if order.is_empty() {
            return Err(Invalid("empty dataset".into()));
        }
        let decisions = lines::<Decision>(decisions, "decision").collect::<Result<Vec<_>>>()?;
        let mut log = Journal::open(journal.as_ref(), workflow, &inputs, &mut items).await?;
        // Check every decision before dispatching even the first record.
        for decision in decisions {
            let item = items
                .get_mut(&decision.id)
                .ok_or_else(|| Invalid("unknown decision id".into()))?;
            if !item.eligible(options)
                || item.decision.is_some()
                || item
                    .hold
                    .as_ref()
                    .is_none_or(|h| h.ticket != decision.ticket)
            {
                return Err(Invalid(
                    "stale, duplicate or ineligible review ticket".into(),
                ));
            }
            item.decision = Some(decision.review);
        }

        let mut fresh = options.limit.unwrap_or(usize::MAX);
        let mut running = FuturesUnordered::new();
        let mut queue = order.iter();
        loop {
            while running.len() < options.jobs {
                let Some(id) = queue.next() else { break };
                let item = items.get_mut(id).unwrap();
                if !item.eligible(options) || (item.hold.is_some() && item.decision.is_none()) {
                    continue;
                }
                if item.status == Status::Pending {
                    if fresh == 0 {
                        continue;
                    }
                    fresh -= 1;
                }
                let resume = item
                    .decision
                    .take()
                    .map(|decision| (item.hold.as_ref().unwrap().state.as_ref().clone(), decision));
                log.record(id, item, Event::Started).await?;
                item.ran = true;
                running.push(execute(self, workflow, inputs.remove(id).unwrap(), resume));
            }
            let Some((id, event)) = running.next().await else {
                break;
            };
            log.record(&id, items.get_mut(&id).unwrap(), event).await?;
        }
        let mut counts = Counts::default();
        let rows = order
            .into_iter()
            .map(|id| items.remove(&id).unwrap().into_row(id, &mut counts))
            .collect();
        Ok(BatchReport { counts, rows })
    }
}
