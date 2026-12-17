//! Compare two raw supplier quotations without a provider or network connection.
use riceprompt_engine::{Engine, ExecutionStatus};
use serde_json::{json, Value};
use std::error::Error;
use std::path::Path;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/quote_evidence");
    let mut request: Value = serde_json::from_slice(&std::fs::read(dir.join("request.json"))?)?;
    let mut documents = Vec::new();
    for id in ["harbor-quote.txt", "ridge-quote.txt"] {
        documents.push(json!({"id": id, "text": std::fs::read_to_string(dir.join(id))?}));
    }
    request["documents"] = documents.into();
    let engine = Engine::builder().build().await?;
    let run = engine
        .run_yaml(include_str!("workflow.yaml"), request)
        .await?;
    if run.status != ExecutionStatus::Success {
        return Err(format!("quotation workflow {:?}: {:?}", run.status, run.error).into());
    }
    println!("{}", serde_json::to_string_pretty(&run.output)?);
    Ok(())
}
