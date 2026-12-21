use riceprompt_engine::{Engine, ExecutionStatus};
use serde_json::{json, Value};
const FLOW: &str = include_str!("../examples/feed_alerts/workflow.yaml");
async fn run(flow: &str, v: Value) -> Result<Value, String> {
    let r = Engine::builder()
        .build()
        .await
        .unwrap()
        .run_yaml(flow, json!({"feed_json":v.to_string()}))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(r.status, ExecutionStatus::Success);
    Ok(r.output["report"].clone())
}
fn feed(items: Value) -> Value {
    json!({"version":"https://jsonfeed.org/version/1.1","items":items})
}
#[tokio::test]
async fn exported_feed_produces_explainable_alerts() {
    let r = run(
        FLOW,
        serde_json::from_str(include_str!("../examples/feed_alerts/feed.json")).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(r["item_count"], 3);
    assert_eq!(r["matched_items"], 1);
    assert_eq!(r["alert_count"], 2);
    assert_eq!(r["rule_counts"], json!({"security":1,"releases":1}));
    assert_eq!(r["alerts"][0]["source_index"], 0);
    assert_eq!(r["alerts"][0]["url"], "https://example.org/patch");
    assert_eq!(
        r["alerts"][0]["evidence"],
        json!([{"term":"security","in_title":true,"in_text":false},{"term":"vulnerability","in_title":false,"in_text":true}])
    );
}
#[tokio::test]
async fn exclusions_override_matches_and_summary_is_supported() {
    let r = run(
        FLOW,
        feed(json!([
 {"id":"a","summary":"SECURITY sponsored"},
 {"id":"b","summary":"RELEASE notes"},
 {"id":"c","content_text":"nothing"}])),
    )
    .await
    .unwrap();
    assert_eq!(r["matched_items"], 1);
    assert_eq!(r["unmatched_items"], 2);
    assert_eq!(r["alerts"][0]["item_id"], "b");
    assert!(r["alerts"][0]["url"].is_null());
}
#[tokio::test]
async fn unsupported_and_malformed_items_fail_closed() {
    for items in [
        json!([{"id":"x","content_html":"<p>security</p>"}]),
        json!([{"id":"","summary":"ok"}]),
        json!([{"id":"x","summary":"ok"},{"id":"x","summary":"also"}]),
        json!([{"id":"x","summary":"ok","url":"javascript:alert(1)"}]),
        json!([{"id":"x","summary":"ok","url":"https://user:pass@example.org"}]),
    ] {
        assert!(run(FLOW, feed(items)).await.is_err());
    }
    assert!(run(FLOW, json!({"version":"unknown","items":[]}))
        .await
        .is_err());
}
#[tokio::test]
async fn empty_feed_and_limits_are_explicit() {
    assert_eq!(run(FLOW, feed(json!([]))).await.unwrap()["alert_count"], 0);
    assert!(run(
        FLOW,
        feed(json!([{"id":"a","content_text":"x".repeat(2*1024*1024)}]))
    )
    .await
    .unwrap_err()
    .contains("2 MiB"));
    let items = (0..2001)
        .map(|i| json!({"id":i.to_string(),"summary":"ok"}))
        .collect::<Vec<_>>();
    assert!(run(FLOW, feed(json!(items)))
        .await
        .unwrap_err()
        .contains("2000"));
}
#[tokio::test]
async fn invalid_rules_are_errors_not_empty_alert_reports() {
    for f in [
        FLOW.replace("any: [release]", "any: []"),
        FLOW.replace("id: releases", "id: security"),
        FLOW.replace("any: [release]", "any: [' ']"),
    ] {
        assert!(run(&f, feed(json!([]))).await.is_err());
    }
}
#[tokio::test]
async fn unicode_excerpt_is_bounded_and_matching_is_case_insensitive() {
    let text = "中文".repeat(150) + " SECURITY";
    let r = run(FLOW, feed(json!([{"id":"a","content_text":text}])))
        .await
        .unwrap();
    assert_eq!(r["alert_count"], 1);
    assert_eq!(
        r["alerts"][0]["excerpt"].as_str().unwrap().chars().count(),
        240
    );
    assert_eq!(r["alerts"][0]["evidence"][0]["in_text"], true);
}
