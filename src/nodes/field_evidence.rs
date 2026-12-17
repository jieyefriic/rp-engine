//! Literal document extraction, exact source verification and cross-document field review.
use super::{resolve_variables, CustomNode};
use crate::{EngineError, ExecutionConfig, ExecutionState, NodeConfig};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Deserialize)]
struct Document {
    id: String,
    text: String,
}

#[derive(Deserialize)]
struct Field {
    id: String,
    #[serde(default)]
    labels: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Candidate {
    entity: String,
    field: String,
    value: String,
    document_id: String,
    quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_byte: Option<usize>,
}

#[derive(Deserialize, Serialize)]
struct Evidence {
    #[serde(flatten)]
    candidate: Candidate,
    #[serde(flatten)]
    check: Check,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Check {
    Verified { span: Span },
    Unverified { reason: String },
}

#[derive(Deserialize, Serialize)]
struct Span {
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    end_line: usize,
}

type Variables = HashMap<String, Value>;

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::InvalidOperation(message.into())
}

fn take<T: DeserializeOwned>(vars: &mut Variables, key: &str) -> Result<T, EngineError> {
    let value = vars
        .remove(key)
        .ok_or_else(|| invalid(format!("missing binding '{key}'")))?;
    serde_json::from_value(value).map_err(|e| invalid(format!("invalid '{key}': {e}")))
}

fn unique_ids<'a>(ids: impl Iterator<Item = &'a str>, kind: &str) -> Result<(), EngineError> {
    let mut seen = HashSet::new();
    for id in ids {
        if id.trim().is_empty() || !seen.insert(id) {
            return Err(invalid(format!("empty or duplicate {kind}: {id:?}")));
        }
    }
    Ok(())
}

fn documents(vars: &mut Variables) -> Result<Vec<Document>, EngineError> {
    let docs: Vec<Document> = take(vars, "documents")?;
    unique_ids(docs.iter().map(|d| d.id.as_str()), "document id")?;
    Ok(docs)
}

fn fields(vars: &mut Variables) -> Result<Vec<Field>, EngineError> {
    let fields: Vec<Field> = take(vars, "fields")?;
    if fields.is_empty() {
        return Err(invalid("fields must contain at least one field"));
    }
    unique_ids(fields.iter().map(|f| f.id.as_str()), "field id")?;
    Ok(fields)
}

pub(crate) struct ExtractLabeledFields;

#[async_trait]
impl CustomNode for ExtractLabeledFields {
    fn node_type(&self) -> &str {
        "extract_labeled_fields"
    }

    async fn execute(
        &self,
        node: &NodeConfig,
        state: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<Variables, EngineError> {
        let mut vars = resolve_variables(&node.variables, state);
        let docs = documents(&mut vars)?;
        let fields = fields(&mut vars)?;
        let entity_label: String = take(&mut vars, "entity_label")?;
        if entity_label.trim().is_empty() {
            return Err(invalid("entity_label must be nonempty"));
        }
        let mut labels = HashMap::new();
        for field in &fields {
            if field.labels.is_empty() {
                return Err(invalid(format!(
                    "field '{}' needs at least one label",
                    field.id
                )));
            }
            for label in &field.labels {
                let label = label.trim();
                if label.is_empty()
                    || label == entity_label.trim()
                    || labels.insert(label, &field.id).is_some()
                {
                    return Err(invalid(format!(
                        "empty or ambiguous field label: {label:?}"
                    )));
                }
            }
        }

        let mut candidates = Vec::new();
        let mut entities = Vec::new();
        let mut seen_entities = HashSet::new();
        for doc in docs {
            let mut entity = "";
            let mut offset = 0;
            for line in doc.text.split_inclusive('\n') {
                let start = offset;
                offset += line.len();
                let quote = line.trim_end_matches(['\r', '\n']);
                let Some((label, raw)) = quote.split_once([':', '：']) else {
                    continue;
                };
                let value = raw.trim();
                let label = label.trim();
                if label == entity_label.trim() {
                    entity = value;
                    if !entity.is_empty() && seen_entities.insert(entity.to_string()) {
                        entities.push(entity.to_string());
                    }
                } else if let Some(field) = labels.get(label) {
                    if !entity.is_empty() && !value.is_empty() {
                        candidates.push(Candidate {
                            entity: entity.into(),
                            field: (*field).clone(),
                            value: value.into(),
                            document_id: doc.id.clone(),
                            quote: quote.into(),
                            start_byte: Some(start),
                        });
                    }
                }
            }
        }
        Ok(HashMap::from([
            ("entities".into(), json!(entities)),
            ("candidates".into(), json!(candidates)),
        ]))
    }
}

pub(crate) struct VerifyFieldEvidence;

struct IndexedText {
    text: String,
    line_starts: Vec<usize>,
}

impl IndexedText {
    fn new(text: String) -> Self {
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self { text, line_starts }
    }

    fn line_at(&self, byte: usize) -> usize {
        self.line_starts.partition_point(|start| *start <= byte)
    }
}

// Disallow fragments of identifiers and numeric amounts (e.g. 4 in 14, 1 in 1.5).
// Non-ASCII prose can directly adjoin a value in unspaced scripts.
fn contains_value(text: &str, quote_start: usize, quote: &str, value: &str) -> bool {
    let token = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let Some((&first, &last)) = value.as_bytes().first().zip(value.as_bytes().last()) else {
        return false;
    };
    let mut offset = 0;
    while let Some(found) = quote[offset..].find(value) {
        let index = offset + found;
        let start = quote_start + index;
        let before = &text.as_bytes()[..start];
        let after = &text.as_bytes()[start + value.len()..];
        let left_fragment = before.last().is_some_and(|&b| token(b) && token(first))
            || (first.is_ascii_digit()
                && matches!(before, [.., b'+' | b'-'] | [.., b'0'..=b'9', b'.' | b',']));
        let right_fragment = after.first().is_some_and(|&b| token(b) && token(last))
            || (last.is_ascii_digit() && matches!(after, [b'.' | b',', b'0'..=b'9', ..]));
        if !left_fragment && !right_fragment {
            return true;
        }
        // The next possible value may overlap this rejected occurrence.
        offset = index + value.chars().next().unwrap().len_utf8();
    }
    false
}

fn locate(
    candidate: &Candidate,
    docs: &HashMap<String, IndexedText>,
) -> Result<Span, &'static str> {
    let doc = docs.get(&candidate.document_id).ok_or("unknown_document")?;
    let text = &doc.text;
    if candidate.quote.trim().is_empty() {
        return Err("empty_quote");
    }
    let quote = &candidate.quote;
    let start = if let Some(start) = candidate.start_byte {
        if !text
            .get(start..)
            .is_some_and(|tail| tail.starts_with(quote))
        {
            return Err("offset_mismatch");
        }
        start
    } else {
        let start = text.find(quote).ok_or("quote_not_found")?;
        // Advance one Unicode scalar so overlapping occurrences are ambiguous too.
        let next = start + quote.chars().next().unwrap().len_utf8();
        if text[next..].contains(quote) {
            return Err("ambiguous_quote");
        }
        start
    };
    if candidate.value.trim().is_empty() || !contains_value(text, start, quote, &candidate.value) {
        return Err("value_not_in_quote");
    }
    Ok(Span {
        start_byte: start,
        end_byte: start + quote.len(),
        start_line: doc.line_at(start),
        end_line: doc.line_at(start + quote.len() - 1),
    })
}

#[async_trait]
impl CustomNode for VerifyFieldEvidence {
    fn node_type(&self) -> &str {
        "verify_field_evidence"
    }

    async fn execute(
        &self,
        node: &NodeConfig,
        state: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<Variables, EngineError> {
        let mut vars = resolve_variables(&node.variables, state);
        let docs = documents(&mut vars)?
            .into_iter()
            .map(|doc| (doc.id, IndexedText::new(doc.text)))
            .collect();
        let mut candidates: Vec<Candidate> = take(&mut vars, "candidates")?;
        if vars.contains_key("additional_candidates") {
            candidates.extend(take::<Vec<Candidate>>(&mut vars, "additional_candidates")?);
        }
        let evidence: Vec<_> = candidates
            .into_iter()
            .map(|candidate| {
                let check = match locate(&candidate, &docs) {
                    Ok(span) => Check::Verified { span },
                    Err(reason) => Check::Unverified {
                        reason: reason.into(),
                    },
                };
                Evidence { candidate, check }
            })
            .collect();
        Ok(HashMap::from([("evidence".into(), json!(evidence))]))
    }
}

pub(crate) struct ReconcileFieldEvidence;

fn reconcile(entity: &str, field: &str, records: Vec<Evidence>) -> Value {
    let mut values: BTreeMap<String, Vec<Evidence>> = BTreeMap::new();
    let mut rejected = Vec::new();
    for record in records {
        match record.check {
            Check::Verified { .. } => values
                .entry(record.candidate.value.clone())
                .or_default()
                .push(record),
            Check::Unverified { .. } => rejected.push(record),
        }
    }
    let status = match (values.len(), rejected.is_empty()) {
        (0, true) => "missing",
        (0, false) => "unverified",
        (1, true) => "verified",
        (1, false) => "needs_review",
        _ => "conflict",
    };
    json!({"entity":entity, "field":field, "status":status, "values":values, "unverified":rejected})
}

#[async_trait]
impl CustomNode for ReconcileFieldEvidence {
    fn node_type(&self) -> &str {
        "reconcile_field_evidence"
    }

    async fn execute(
        &self,
        node: &NodeConfig,
        state: &ExecutionState,
        _: &ExecutionConfig,
    ) -> Result<Variables, EngineError> {
        let mut vars = resolve_variables(&node.variables, state);
        let entities: Vec<String> = take(&mut vars, "entities")?;
        unique_ids(entities.iter().map(String::as_str), "entity")?;
        let fields = fields(&mut vars)?;
        let evidence: Vec<Evidence> = take(&mut vars, "evidence")?;
        let mut groups = BTreeMap::new();
        for record in evidence {
            let key = (
                record.candidate.entity.clone(),
                record.candidate.field.clone(),
            );
            groups.entry(key).or_insert_with(Vec::new).push(record);
        }
        let mut results = Vec::new();
        let mut review = Vec::new();
        for entity in &entities {
            for field in &fields {
                let key = (entity.clone(), field.id.clone());
                let row = reconcile(entity, &field.id, groups.remove(&key).unwrap_or_default());
                if row["status"] != "verified" {
                    review.push(json!({"entity":entity, "field":field.id, "reason":row["status"]}));
                }
                results.push(row);
            }
        }
        for ((entity, field), records) in groups {
            review.push(json!({"entity":entity, "field":field, "reason":"unexpected_target", "evidence":records}));
        }
        Ok(HashMap::from([
            ("results".into(), Value::Array(results)),
            ("review".into(), Value::Array(review)),
        ]))
    }
}
