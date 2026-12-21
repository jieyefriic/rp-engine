//! Offline dependency-only scheduling, with integer durations in caller-defined units.
use super::{resolve_variables, NodeExecutor};
use crate::{EngineError, ExecutionConfig, ExecutionState, YamlNode};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
fn fail(s: impl Into<String>) -> EngineError {
    EngineError::NodeExecutionFailed(s.into())
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    tasks: Vec<Task>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    id: String,
    duration: u64,
    #[serde(default)]
    depends_on: Vec<String>,
}
impl Manifest {
    fn graph(&self) -> Result<BTreeMap<&str, usize>, EngineError> {
        if self.tasks.is_empty() || self.tasks.len() > 1000 {
            return Err(fail("expected 1..1000 tasks"));
        }
        let mut ids = BTreeMap::new();
        let mut edges = 0;
        for (i, t) in self.tasks.iter().enumerate() {
            if t.id.trim().is_empty()
                || t.id.len() > 128
                || t.duration > 1_000_000_000
                || ids.insert(t.id.as_str(), i).is_some()
            {
                return Err(fail("task IDs must be unique, nonblank, <=128 bytes; durations must be <=1000000000"));
            }
            edges += t.depends_on.len();
            if edges > 10000 {
                return Err(fail("more than 10000 dependencies"));
            }
        }
        for t in &self.tasks {
            let mut seen = BTreeSet::new();
            for dep in &t.depends_on {
                if dep == &t.id || !ids.contains_key(dep.as_str()) || !seen.insert(dep) {
                    return Err(fail(format!(
                        "task {:?}: missing, self or duplicate dependency",
                        t.id
                    )));
                }
            }
        }
        Ok(ids)
    }
}
pub(super) struct ProjectManifest;
#[async_trait]
impl NodeExecutor for ProjectManifest {
    async fn execute(
        &self,
        n: &YamlNode,
        s: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let vars = resolve_variables(&n.config.variables, s);
        let text = vars
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("project_manifest requires text"))?;
        if text.len() > 2 * 1024 * 1024 {
            return Err(fail("manifest exceeds 2 MiB"));
        }
        let manifest: Manifest = serde_json::from_str(text).map_err(|_| {
            fail("expected JSON object with tasks: id, unsigned duration, optional depends_on")
        })?;
        manifest.graph()?;
        Ok(HashMap::from([("manifest".into(), json!(manifest))]))
    }
}
pub(super) struct CriticalPath;
#[async_trait]
impl NodeExecutor for CriticalPath {
    async fn execute(
        &self,
        n: &YamlNode,
        s: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let mut vars = resolve_variables(&n.config.variables, s);
        let manifest: Manifest = serde_json::from_value(
            vars.remove("manifest")
                .ok_or_else(|| fail("critical_path requires manifest"))?,
        )
        .map_err(|_| fail("invalid project manifest"))?;
        let ids = manifest.graph()?;
        let len = manifest.tasks.len();
        let mut next = vec![Vec::new(); len];
        let mut degrees = vec![0; len];
        let mut ready = BTreeSet::new();
        for (i, t) in manifest.tasks.iter().enumerate() {
            degrees[i] = t.depends_on.len();
            if degrees[i] == 0 {
                ready.insert(t.id.as_str());
            }
            for dep in &t.depends_on {
                next[ids[dep.as_str()]].push(i);
            }
        }
        let (mut start, mut finish) = (vec![0u64; len], vec![0u64; len]);
        let mut order = Vec::new();
        while let Some(id) = ready.pop_first() {
            let i = ids[id];
            order.push(i);
            finish[i] = start[i] + manifest.tasks[i].duration;
            for &j in &next[i] {
                start[j] = start[j].max(finish[i]);
                degrees[j] -= 1;
                if degrees[j] == 0 {
                    ready.insert(&manifest.tasks[j].id);
                }
            }
        }
        if order.len() != len {
            return Err(fail(
                "dependency cycle: no complete project schedule exists",
            ));
        }
        let duration = *finish.iter().max().unwrap();
        let mut latest = vec![duration; len];
        let mut latest_start = vec![0; len];
        for &i in order.iter().rev() {
            if !next[i].is_empty() {
                latest[i] = next[i].iter().map(|&j| latest_start[j]).min().unwrap();
            }
            latest_start[i] = latest[i] - manifest.tasks[i].duration;
        }
        // Return all critical links, not just one arbitrarily selected path.
        let mut links = Vec::new();
        let mut tasks = Vec::new();
        for (&id, &i) in &ids {
            let slack = latest_start[i] - start[i];
            tasks.push(json!({"id":id,"duration":manifest.tasks[i].duration,"earliest_start":start[i],"earliest_finish":finish[i],
    "latest_start":latest_start[i],"latest_finish":latest[i],"slack":slack,"critical":slack==0}));
            let mut children = next[i].clone();
            children.sort_by_key(|&j| &manifest.tasks[j].id);
            for j in children {
                if slack == 0 && latest_start[j] == start[j] && finish[i] == start[j] {
                    links.push(json!({"from":id,"to":manifest.tasks[j].id}));
                }
            }
        }
        Ok(HashMap::from([(
            "report".into(),
            json!({"duration":duration,"tasks":tasks,"critical_edges":links,
    "topological_order":order.iter().map(|&i|&manifest.tasks[i].id).collect::<Vec<_>>()}),
        )]))
    }
}
