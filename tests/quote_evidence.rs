//! Exercise the three document nodes through the public YAML engine entry point.
use riceprompt_engine::{Engine, ExecutionResult, ExecutionStatus};
use serde_json::{json, Value};

const WORKFLOW: &str = include_str!("../examples/quote_evidence/workflow.yaml");
const HARBOR: &str = include_str!("../examples/quote_evidence/harbor-quote.txt");
const RIDGE: &str = include_str!("../examples/quote_evidence/ridge-quote.txt");

fn fixture() -> Value {
    let mut input: Value =
        serde_json::from_str(include_str!("../examples/quote_evidence/request.json")).unwrap();
    input["documents"] =
        json!([{"id":"harbor-quote.txt","text":HARBOR},{"id":"ridge-quote.txt","text":RIDGE}]);
    input
}

async fn run(input: Value) -> ExecutionResult {
    let result = Engine::builder()
        .build()
        .await
        .unwrap()
        .run_yaml(WORKFLOW, input)
        .await
        .unwrap();
    assert_eq!(
        result.status,
        ExecutionStatus::Success,
        "{:?}",
        result.error
    );
    result
}

#[tokio::test]
async fn two_raw_quotes_yield_conflict_agreement_missing_and_unverified() {
    let input = fixture();
    let out = run(input.clone()).await.output;
    let rows = out["results"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows.iter()
            .map(|r| r["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["conflict", "verified", "missing", "unverified"]
    );
    let lead = &rows[0]["values"];
    assert_eq!(lead.as_object().unwrap().len(), 2);
    for (value, doc, i) in [
        ("14 天", "harbor-quote.txt", 0),
        ("21 天", "ridge-quote.txt", 1),
    ] {
        let record = &lead[value][0];
        assert_eq!(record["document_id"], doc);
        let span = &record["span"];
        let start = span["start_byte"].as_u64().unwrap() as usize;
        let end = span["end_byte"].as_u64().unwrap() as usize;
        assert_eq!(
            input["documents"][i]["text"]
                .as_str()
                .unwrap()
                .get(start..end),
            record["quote"].as_str()
        );
        assert_eq!(span["start_line"], 3);
        assert_eq!(span["end_line"], 3);
    }
    assert_eq!(rows[1]["values"]["50 件/箱"].as_array().unwrap().len(), 2);
    assert_eq!(rows[2]["unverified"], json!([]));
    assert_eq!(rows[3]["values"], json!({}));
    assert_eq!(rows[3]["unverified"][0]["reason"], "quote_not_found");
    assert_eq!(
        out["review"],
        json!([
            {"entity":"SEAL-42","field":"lead_time","reason":"conflict"},
            {"entity":"SEAL-42","field":"valid_until","reason":"missing"},
            {"entity":"SEAL-42","field":"warranty","reason":"unverified"}
        ])
    );
}

#[tokio::test]
async fn source_edits_change_results_without_changing_workflow_or_claims() {
    let mut input = fixture();
    input["documents"][1]["text"] = json!(RIDGE.replace("21 天", "14 天") + "质保：36 个月\n");
    let out = run(input).await.output;
    assert_eq!(out["results"][0]["status"], "verified");
    assert_eq!(
        out["results"][0]["values"]["14 天"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // One extraction and one independent proposal refer to the same quote.
    assert_eq!(out["results"][3]["status"], "verified");
    assert_eq!(out["review"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn repeated_quotes_need_a_valid_utf8_byte_anchor_and_values_must_be_verbatim() {
    let text = "甲甲甲\r\nsecond line\nend";
    let mut claims = Vec::new();
    for (doc, quote, value, offset) in [
        ("doc", "甲甲", "甲", None),
        ("doc", "甲甲", "甲", Some(3)),
        ("doc", "甲甲", "甲", Some(1)),
        ("doc", "甲甲", "甲", Some(999)),
        ("other", "甲甲", "甲", None),
        ("doc", "second line", "changed", None),
        ("doc", "second line\nend", "second", None),
        ("doc", "", "", None),
    ] {
        claims.push(json!({"entity":"A","field":"x","document_id":doc,"quote":quote,"value":value,"start_byte":offset}));
    }
    let out = run(json!({"documents":[{"id":"doc","text":text}],"entities":["A"],"fields":[{"id":"x","labels":["标签"]}],"proposals":claims})).await.output;
    let row = &out["results"][0];
    assert_eq!(row["status"], "conflict");
    assert_eq!(
        row["values"]["甲"][0]["span"],
        json!({"start_byte":3,"end_byte":9,"start_line":1,"end_line":1})
    );
    let multi = &row["values"]["second"][0]["span"];
    assert_eq!(multi["start_line"], 2);
    assert_eq!(multi["end_line"], 3);
    let reasons: Vec<_> = row["unverified"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            "ambiguous_quote",
            "offset_mismatch",
            "offset_mismatch",
            "unknown_document",
            "value_not_in_quote",
            "empty_quote"
        ]
    );
}

#[tokio::test]
async fn scopes_reset_between_documents_and_out_of_scope_claims_stay_in_review() {
    let input = json!({"documents":[
        {"id":"first","text":"Qty: ignored\r\n物料: A\r\nQty: 5\r\n物料: B\r\nQty: 6"},
        {"id":"second","text":"Qty: leaked\n物料: C\nQty: 7\n物料：\nQty: ignored"}
    ], "fields":[{"id":"qty","labels":["Qty"]}],"entities":["A","B","absent"]});
    let out = run(input).await.output;
    assert_eq!(out["results"][0]["values"]["5"][0]["quote"], "Qty: 5");
    assert_eq!(out["results"][1]["status"], "verified");
    assert_eq!(out["results"][2]["status"], "missing");
    assert_eq!(out["review"][1]["reason"], "unexpected_target");
    assert_eq!(out["review"][1]["entity"], "C");
    assert_eq!(out["review"][1]["evidence"][0]["value"], "7");
}

#[tokio::test]
async fn rejected_claim_never_overwrites_a_located_value() {
    let mut input = fixture();
    input["proposals"] = json!([{"entity":"SEAL-42","field":"pack_size","value":"20","document_id":"ridge-quote.txt","quote":"装箱数量: 20"}]);
    let out = run(input).await.output;
    let row = &out["results"][1];
    assert_eq!(row["status"], "needs_review");
    assert_eq!(row["values"].as_object().unwrap().len(), 1);
    assert_eq!(row["unverified"][0]["value"], "20");
    assert_eq!(row["unverified"][0]["reason"], "quote_not_found");
}

#[tokio::test]
async fn rejects_ambiguous_source_ids_field_definitions_and_malformed_proposals() {
    let engine = Engine::builder().build().await.unwrap();
    for (key, value, fragment) in [
        (
            "documents",
            json!([{"id":"x","text":"one"},{"id":"x","text":"two"}]),
            "duplicate document id",
        ),
        (
            "fields",
            json!([{"id":"x","labels":["A"]},{"id":"x","labels":["B"]}]),
            "duplicate field id",
        ),
        (
            "fields",
            json!([{"id":"x","labels":["交期"]},{"id":"y","labels":["交期"]}]),
            "ambiguous field label",
        ),
        (
            "proposals",
            json!([{"field":"lead_time"}]),
            "additional_candidates",
        ),
        ("entities", json!(["A", "A"]), "duplicate entity"),
    ] {
        let mut input = fixture();
        input[key] = value;
        let message = match engine.run_yaml(WORKFLOW, input).await {
            Ok(result) => {
                assert_eq!(result.status, ExecutionStatus::Error);
                result.error.unwrap()
            }
            Err(e) => e.to_string(),
        };
        assert!(message.contains(fragment), "{message}");
    }
}

#[tokio::test]
async fn parts_of_numbers_and_identifiers_do_not_become_verified_values() {
    let text = "交期为14 天。 Price: -12.50 USD. Code: HAM42. Rate: 1,500.";
    let values = [
        "4 天", "12.50", "-12", "50", "AM42", "500", "14 天", "-12.50", "HAM42", "1,500",
    ];
    let mut proposals = values
        .iter()
        .map(|value| {
            json!({
                "entity":"A","field":"x","document_id":"doc","quote":text,"value":value
            })
        })
        .collect::<Vec<_>>();
    proposals
        .push(json!({"entity":"A","field":"x","document_id":"doc","quote":"4 天","value":"4 天"}));
    let out = run(json!({"documents":[{"id":"doc","text":text}],"entities":["A"],"fields":[{"id":"x","labels":["X"]}],"proposals":proposals})).await.output;
    let row = &out["results"][0];
    assert_eq!(row["unverified"].as_array().unwrap().len(), 7);
    for value in &values[6..] {
        assert!(row["values"].get(*value).is_some(), "{value}");
    }
}

#[tokio::test]
async fn existing_application_node_with_same_yaml_name_keeps_precedence() {
    use riceprompt_engine::{CustomNode, EngineError, ExecutionConfig, ExecutionState, NodeConfig};
    use std::collections::HashMap;
    use std::sync::Arc;

    struct ApplicationVerifier;
    #[async_trait::async_trait]
    impl CustomNode for ApplicationVerifier {
        fn node_type(&self) -> &str {
            "verify_field_evidence"
        }
        async fn execute(
            &self,
            _: &NodeConfig,
            _: &ExecutionState,
            _: &ExecutionConfig,
        ) -> Result<HashMap<String, Value>, EngineError> {
            Ok(HashMap::from([("evidence".into(), json!([]))]))
        }
    }
    let engine = Engine::builder()
        .register_node(Arc::new(ApplicationVerifier))
        .build()
        .await
        .unwrap();
    let output = engine.run_yaml(WORKFLOW, fixture()).await.unwrap();
    assert_eq!(output.status, ExecutionStatus::Success);
    assert!(output.output["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["status"] == "missing"));
}
