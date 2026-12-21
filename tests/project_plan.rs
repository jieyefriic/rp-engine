use riceprompt_engine::{Engine, ExecutionStatus};
use serde_json::{json, Value};
const FLOW: &str = include_str!("../examples/project_plan/workflow.yaml");
async fn run(v: Value) -> Result<Value, String> {
    let r = Engine::builder()
        .build()
        .await
        .unwrap()
        .run_yaml(FLOW, json!({"project_json":v.to_string()}))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(r.status, ExecutionStatus::Success);
    Ok(r.output["report"].clone())
}
#[tokio::test]
async fn project_file_becomes_a_critical_path_report() {
    let input: Value =
        serde_json::from_str(include_str!("../examples/project_plan/project.json")).unwrap();
    let r = run(input).await.unwrap();
    assert_eq!(r["duration"], 12);
    let copy = r["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "copy")
        .unwrap();
    assert_eq!(
        *copy,
        json!({"id":"copy","duration":4,"earliest_start":2,"earliest_finish":6,"latest_start":6,"latest_finish":10,"slack":4,"critical":false})
    );
    assert_eq!(
        r["critical_edges"],
        json!([{"from":"brief","to":"design"},{"from":"build","to":"review"},{"from":"design","to":"build"},{"from":"review","to":"launch"}])
    );
}
#[tokio::test]
async fn all_tied_paths_and_zero_duration_milestones_are_preserved() {
    let r=run(json!({"tasks":[{"id":"a","duration":2},{"id":"b","duration":2},{"id":"end","duration":0,"depends_on":["b","a"]}]})).await.unwrap();
    assert_eq!(r["duration"], 2);
    assert!(r["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["critical"] == true));
    assert_eq!(
        r["critical_edges"],
        json!([{"from":"a","to":"end"},{"from":"b","to":"end"}])
    );
}
#[tokio::test]
async fn independent_components_and_reordering_are_deterministic() {
    let mut tasks = vec![
        json!({"id":"short","duration":1}),
        json!({"id":"long","duration":5}),
    ];
    let a = run(json!({"tasks":tasks})).await.unwrap();
    tasks.reverse();
    assert_eq!(a, run(json!({"tasks":tasks})).await.unwrap());
    assert_eq!(a["tasks"][1]["slack"], 4);
}
#[tokio::test]
async fn invalid_graphs_fail_instead_of_returning_partial_schedules() {
    for tasks in [
        json!([]),
        json!([{"id":"a","duration":1,"depends_on":["missing"]}]),
        json!([{"id":"a","duration":1},{"id":"a","duration":2}]),
        json!([{"id":"a","duration":1,"depends_on":["a"]}]),
        json!([{"id":"a","duration":1,"depends_on":["b"]},{"id":"b","duration":1,"depends_on":["a"]}]),
        json!([{"id":"a","duration":-1}]),
        json!([{"id":"a","duration":1.5}]),
        json!([{"id":"a","duration":1000000001}]),
        json!([{"id":" ","duration":1}]),
    ] {
        assert!(run(json!({"tasks":tasks})).await.is_err());
    }
}
#[tokio::test]
async fn task_limit_and_duplicate_dependencies_are_rejected() {
    assert!(run(json!({"tasks":(0..1001).map(|i|json!({"id":i.to_string(),"duration":0})).collect::<Vec<_>>()})).await.is_err());
    assert!(run(
        json!({"tasks":[{"id":"a","duration":1},{"id":"b","duration":1,"depends_on":["a","a"]}]})
    )
    .await
    .is_err());
}
