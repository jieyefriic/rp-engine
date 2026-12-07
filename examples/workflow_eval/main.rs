//! Run the evaluation CLI against a local, ephemeral fake provider.
mod fixture;

use std::process::{ExitCode, Stdio};
use tokio::process::Command;

#[tokio::main]
async fn main() -> ExitCode {
    let server = fixture::start().await;
    let result = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["run", "--offline", "--quiet", "--bin", "rp-eval", "--"])
        .arg(fixture::dir().join("baseline.yaml"))
        .arg(fixture::dir().join("candidate.yaml"))
        .arg(fixture::dir().join("cases.jsonl"))
        .env("RP_EVAL_DEMO_PORT", server.address().port().to_string())
        .env("NO_PROXY", "127.0.0.1")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .expect("launch rp-eval");
    if result.code() == Some(1) {
        server.verify().await;
    }
    ExitCode::from(
        result
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(2),
    )
}
