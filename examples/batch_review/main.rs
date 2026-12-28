//! Offline demonstration. The teacher decision below is simulated.
use riceprompt_engine::{batch::BatchOptions, Engine, PreparedWorkflow};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workflow = PreparedWorkflow::from_yaml(include_str!("grade.yaml"))?;
    let inputs = include_str!("submissions.jsonl");
    let dir = tempfile::tempdir()?;
    let journal = dir.path().join("progress.jsonl");
    let engine = Engine::builder().build().await?;
    let options = BatchOptions {
        jobs: 2,
        limit: Some(2),
        ..Default::default()
    };
    let first = engine
        .run_batch(&workflow, inputs, "", &journal, options)
        .await?;
    println!("First pass\n{}", serde_json::to_string_pretty(&first)?);
    drop(engine);

    // A real application would present the review request and collect a
    // teacher's answer before submitting the decision for this specific row.
    let row = first
        .rows
        .iter()
        .find(|r| r.id == "paper-18")
        .ok_or("missing paper")?;
    let request = row.review.as_ref().ok_or("missing review")?;
    let decision = json!({"id":row.id, "ticket":request.ticket, "review":{"additional_points":1}});
    let engine = Engine::builder().build().await?;
    let final_report = engine
        .run_batch(&workflow, inputs, &decision.to_string(), &journal, options)
        .await?;
    println!(
        "After review\n{}",
        serde_json::to_string_pretty(&final_report)?
    );
    assert_eq!(
        (final_report.counts.completed, final_report.counts.ran),
        (3, 2)
    );
    let replay = engine
        .run_batch(&workflow, inputs, "", &journal, options)
        .await?;
    println!("Records executed on replay: {}", replay.counts.ran);
    assert_eq!(replay.counts.ran, 0);
    Ok(())
}
