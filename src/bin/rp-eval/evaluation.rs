//! Scoring and promotion policy for paired workflow runs.
use riceprompt_engine::{Engine, ExecutionStatus, NodeType, PreparedWorkflow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Case {
    id: String,
    input: Value,
    checks: Vec<Check>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Check {
    path: String,
    expected: Value,
    #[serde(default)]
    critical: bool,
}

pub fn parse_cases(jsonl: &str) -> Result<Vec<Case>, String> {
    let mut cases = Vec::new();
    let mut ids = HashSet::new();
    for (index, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let number = index + 1;
        let case: Case = serde_json::from_str(line).map_err(|e| format!("line {number}: {e}"))?;
        if case.id.trim().is_empty() || !ids.insert(case.id.clone()) {
            return Err(format!(
                "line {number}: empty or duplicate case id {:?}",
                case.id
            ));
        }
        if case.checks.is_empty() {
            return Err(format!("line {number}: at least one check is required"));
        }
        let mut paths = HashSet::new();
        for check in &case.checks {
            if !valid_pointer(&check.path) || !paths.insert(&check.path) {
                return Err(format!(
                    "line {number}: invalid or duplicate JSON pointer {:?}",
                    check.path
                ));
            }
        }
        cases.push(case);
    }
    if cases.is_empty() {
        return Err("dataset contains no cases".into());
    }
    Ok(cases)
}

// Value::pointer accepts literal '~' in addition to RFC 6901 escape sequences.
fn valid_pointer(path: &str) -> bool {
    (path.is_empty() || path.starts_with('/'))
        && path
            .split('~')
            .skip(1)
            .all(|tail| tail.starts_with(['0', '1']))
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Policy {
    pub min_pass_percent: u8,
    pub max_regressions: Option<usize>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min_pass_percent: 1,
            max_regressions: None,
        }
    }
}

#[derive(Serialize)]
pub struct Report {
    format_version: u8,
    summary: Summary,
    cases: Vec<CaseResult>,
    pub gate: Gate,
}

#[derive(Default, Serialize)]
struct Summary {
    cases: usize,
    fields: usize,
    baseline: Score,
    candidate: Score,
    improved_cases: usize,
    regressed_cases: usize,
}

#[derive(Default, Serialize)]
struct Score {
    passed_cases: usize,
    case_pass_percent: f64,
    passed_fields: usize,
}

#[derive(Serialize)]
pub struct Gate {
    pub passed: bool,
    policy: Policy,
    reasons: Vec<Block>,
}

#[derive(Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
enum Block {
    IncompleteRun {
        case_id: String,
        side: &'static str,
        status: ExecutionStatus,
    },
    CriticalMismatch {
        case_id: String,
        path: String,
    },
    BelowBaseline,
    BelowMinPassPercent,
    TooManyRegressions,
}

#[derive(Serialize)]
struct CaseResult {
    id: String,
    baseline_status: ExecutionStatus,
    candidate_status: ExecutionStatus,
    change: Change,
    fields: Vec<FieldResult>,
}

#[derive(Serialize)]
struct FieldResult {
    path: String,
    expected: Value,
    critical: bool,
    baseline: Observation,
    candidate: Observation,
    change: Change,
}

#[derive(Serialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
enum Observation {
    Present(Value),
    Missing,
    RunFailed,
}

impl Observation {
    fn matches(&self, expected: &Value) -> bool {
        matches!(self, Self::Present(value) if value == expected)
    }
}

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Change {
    PassedBoth,
    FailedBoth,
    Improved,
    Regressed,
}

impl Change {
    fn between(baseline: bool, candidate: bool) -> Self {
        match (baseline, candidate) {
            (true, true) => Self::PassedBoth,
            (false, false) => Self::FailedBoth,
            (false, true) => Self::Improved,
            (true, false) => Self::Regressed,
        }
    }
}

struct Run {
    status: ExecutionStatus,
    output: Value,
}

impl Run {
    async fn execute(engine: &Engine, workflow: &PreparedWorkflow, input: &Value) -> Self {
        match engine.run_prepared(workflow, input.clone()).await {
            Ok(result) => {
                // A non-matching branch may finish with no pending nodes and no response.
                let status = if result.status == ExecutionStatus::Success
                    && !workflow.nodes.iter().any(|node| {
                        node.node_type == NodeType::Response
                            && result.executions.contains_key(&node.id)
                    }) {
                    ExecutionStatus::Partial
                } else {
                    result.status
                };
                Self {
                    status,
                    output: Value::Object(result.output.into_iter().collect()),
                }
            }
            Err(_) => Self {
                status: ExecutionStatus::Error,
                output: Value::Null,
            },
        }
    }

    fn observe(&self, path: &str) -> Observation {
        if self.status != ExecutionStatus::Success {
            return Observation::RunFailed;
        }
        match self.output.pointer(path) {
            Some(value) => Observation::Present(value.clone()),
            None => Observation::Missing,
        }
    }
}

pub async fn evaluate(
    engine: &Engine,
    baseline_workflow: &PreparedWorkflow,
    candidate_workflow: &PreparedWorkflow,
    cases: Vec<Case>,
    policy: Policy,
) -> Report {
    let mut summary = Summary {
        cases: cases.len(),
        ..Summary::default()
    };
    let mut results = Vec::with_capacity(cases.len());
    let mut reasons = Vec::new();

    for case in cases {
        let baseline = Run::execute(engine, baseline_workflow, &case.input).await;
        let candidate = Run::execute(engine, candidate_workflow, &case.input).await;
        for (side, run) in [("baseline", &baseline), ("candidate", &candidate)] {
            if run.status != ExecutionStatus::Success {
                reasons.push(Block::IncompleteRun {
                    case_id: case.id.clone(),
                    side,
                    status: run.status,
                });
            }
        }
        let mut fields = Vec::with_capacity(case.checks.len());
        let mut baseline_pass = true;
        let mut candidate_pass = true;
        for check in case.checks {
            let before = baseline.observe(&check.path);
            let after = candidate.observe(&check.path);
            let before_pass = before.matches(&check.expected);
            let after_pass = after.matches(&check.expected);
            baseline_pass &= before_pass;
            candidate_pass &= after_pass;
            summary.fields += 1;
            summary.baseline.passed_fields += usize::from(before_pass);
            summary.candidate.passed_fields += usize::from(after_pass);
            if check.critical && !after_pass && candidate.status == ExecutionStatus::Success {
                reasons.push(Block::CriticalMismatch {
                    case_id: case.id.clone(),
                    path: check.path.clone(),
                });
            }
            fields.push(FieldResult {
                path: check.path,
                expected: check.expected,
                critical: check.critical,
                baseline: before,
                candidate: after,
                change: Change::between(before_pass, after_pass),
            });
        }
        let change = Change::between(baseline_pass, candidate_pass);
        summary.baseline.passed_cases += usize::from(baseline_pass);
        summary.candidate.passed_cases += usize::from(candidate_pass);
        summary.improved_cases += usize::from(change == Change::Improved);
        summary.regressed_cases += usize::from(change == Change::Regressed);
        results.push(CaseResult {
            id: case.id,
            baseline_status: baseline.status,
            candidate_status: candidate.status,
            change,
            fields,
        });
    }

    for score in [&mut summary.baseline, &mut summary.candidate] {
        score.case_pass_percent = 100.0 * score.passed_cases as f64 / summary.cases as f64;
    }
    if summary.candidate.passed_cases < summary.baseline.passed_cases {
        reasons.push(Block::BelowBaseline);
    }
    if (summary.candidate.passed_cases as u128) * 100
        < (summary.cases as u128) * u128::from(policy.min_pass_percent)
    {
        reasons.push(Block::BelowMinPassPercent);
    }
    if policy
        .max_regressions
        .is_some_and(|max| summary.regressed_cases > max)
    {
        reasons.push(Block::TooManyRegressions);
    }
    Report {
        format_version: 1,
        summary,
        cases: results,
        gate: Gate {
            passed: reasons.is_empty(),
            policy,
            reasons,
        },
    }
}
