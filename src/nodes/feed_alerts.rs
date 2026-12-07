//! Offline JSON Feed text projection and explainable topic rules.
use super::{resolve_variables, NodeExecutor};
use crate::{EngineError, ExecutionConfig, ExecutionState, YamlNode};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
fn fail(s: impl Into<String>) -> EngineError {
    EngineError::NodeExecutionFailed(s.into())
}
#[derive(Deserialize)]
struct Feed {
    version: String,
    items: Vec<RawItem>,
}
#[derive(Deserialize)]
struct RawItem {
    id: String,
    url: Option<String>,
    title: Option<String>,
    content_text: Option<String>,
    summary: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: String,
    url: Option<String>,
    title: String,
    text: String,
    source_index: usize,
}
fn check(items: &[Item]) -> Result<(), EngineError> {
    if items.len() > 2000 {
        return Err(fail("feed exceeds 2000 items"));
    }
    let mut ids = HashSet::new();
    let mut positions = HashSet::new();
    let mut bytes = 0;
    for i in items {
        if i.id.trim().is_empty()
            || i.id.len() > 512
            || !ids.insert(&i.id)
            || !positions.insert(i.source_index)
        {
            return Err(fail(
                "item IDs and source positions must be unique; IDs nonblank and <=512 bytes",
            ));
        }
        bytes += i.id.len() + i.title.len() + i.text.len() + i.url.as_ref().map_or(0, String::len);
        if bytes > 2 * 1024 * 1024 {
            return Err(fail("normalized feed exceeds 2 MiB"));
        }
        if let Some(u) = &i.url {
            let url =
                reqwest::Url::parse(u).map_err(|_| fail("item URL must be absolute HTTP(S)"))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(fail("item URL must be HTTP(S) without credentials"));
            }
        }
    }
    Ok(())
}
pub(super) struct JsonFeed;
#[async_trait]
impl NodeExecutor for JsonFeed {
    async fn execute(
        &self,
        n: &YamlNode,
        s: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let v = resolve_variables(&n.config.variables, s);
        let text = v
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("json_feed requires text"))?;
        if text.len() > 2 * 1024 * 1024 {
            return Err(fail("feed exceeds 2 MiB"));
        }
        let feed: Feed =
            serde_json::from_str(text).map_err(|_| fail("invalid JSON Feed text export"))?;
        if !matches!(
            feed.version.as_str(),
            "https://jsonfeed.org/version/1" | "https://jsonfeed.org/version/1.1"
        ) {
            return Err(fail("supported JSON Feed versions: 1 and 1.1"));
        }
        if feed.items.len() > 2000 {
            return Err(fail("feed exceeds 2000 items"));
        }
        let mut items = Vec::new();
        for (source_index, item) in feed.items.into_iter().enumerate() {
            let text=item.content_text.or(item.summary).filter(|t|!t.trim().is_empty()).ok_or_else(||fail(format!("item {source_index}: content_text or nonempty summary required; HTML is not converted")))?;
            items.push(Item {
                id: item.id,
                url: item.url,
                title: item.title.unwrap_or_default(),
                text,
                source_index,
            });
        }
        check(&items)?;
        Ok(HashMap::from([("items".into(), json!(items))]))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: String,
    any: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    rules: Vec<Rule>,
}
pub(super) struct FeedAlerts;
#[async_trait]
impl NodeExecutor for FeedAlerts {
    async fn execute(
        &self,
        n: &YamlNode,
        s: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<HashMap<String, Value>, EngineError> {
        let mut v = resolve_variables(&n.config.variables, s);
        let items: Vec<Item> = serde_json::from_value(
            v.remove("items")
                .ok_or_else(|| fail("feed_alerts requires items"))?,
        )
        .map_err(|_| fail("invalid normalized feed"))?;
        check(&items)?;
        let opts: Rules = serde_json::from_value(json!(n.config.operation))
            .map_err(|_| fail("expected operation.rules with id, any and optional exclude"))?;
        if opts.rules.is_empty() || opts.rules.len() > 32 {
            return Err(fail("expected 1..32 rules"));
        }
        let mut ids = HashSet::new();
        for r in &opts.rules {
            if r.id.trim().is_empty()
                || r.id.len() > 128
                || !ids.insert(&r.id)
                || r.any.is_empty()
                || r.any.len() + r.exclude.len() > 16
                || r.any
                    .iter()
                    .chain(&r.exclude)
                    .any(|t| t.trim().is_empty() || t.len() > 128)
            {
                return Err(fail("invalid rule ID or terms: unique IDs, nonempty any, <=16 nonblank terms of <=128 bytes"));
            }
        }
        let mut alerts = Vec::new();
        let mut matched_items = 0;
        let mut counts = std::collections::BTreeMap::new();
        for r in &opts.rules {
            counts.insert(&r.id, 0usize);
        }
        for item in &items {
            let title = item.title.to_lowercase();
            let text = item.text.to_lowercase();
            let mut matched = false;
            for r in &opts.rules {
                let contains = |term: &str| {
                    let term = term.to_lowercase();
                    title.contains(&term) || text.contains(&term)
                };
                if r.exclude.iter().any(|t| contains(t)) {
                    continue;
                }
                let evidence:Vec<_>=r.any.iter().filter(|t|contains(t)).map(|t|json!({"term":t,"in_title":title.contains(&t.to_lowercase()),"in_text":text.contains(&t.to_lowercase())})).collect();
                if evidence.is_empty() {
                    continue;
                }
                *counts.get_mut(&r.id).unwrap() += 1;
                matched = true;
                alerts.push(json!({"rule_id":r.id,"item_id":item.id,"source_index":item.source_index,"url":item.url,"title":item.title,
      "excerpt":item.text.chars().take(240).collect::<String>(),"evidence":evidence}));
            }
            if matched {
                matched_items += 1;
            }
        }
        Ok(HashMap::from([(
            "report".into(),
            json!({"item_count":items.len(),"matched_items":matched_items,"unmatched_items":items.len()-matched_items,
   "alert_count":alerts.len(),"rule_counts":counts,"alerts":alerts}),
        )]))
    }
}
