//! Run and resume independent JSONL records against a prepared workflow.
use riceprompt_engine::{batch::BatchOptions, engine::load_workflow_file, Engine};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

const USAGE: &str = "Usage: rp-batch WORKFLOW.yaml RECORDS.jsonl JOURNAL [--jobs N] [--limit N]
                [--decisions REVIEWS.jsonl] [--retry-failed] [--retry-interrupted]
Each record is a workflow input with a unique string id. Use the SAME private journal on restart.
--jobs limits concurrent records (default 1). --limit admits N new records (0 for review only).
Decisions have id, ticket and review (an object). Retries can repeat external side effects.
Writes a JSON report. Exit 0 = complete, 1 = unfinished rows, 2 = usage/input/storage error.";

fn read(path: &PathBuf) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn number(value: Option<OsString>, flag: &str) -> Result<usize, String> {
    value
        .and_then(|s| s.to_str()?.parse().ok())
        .ok_or_else(|| format!("expected an unsigned integer for {flag}"))
}

async fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args_os().skip(1);
    let workflow = args.next().ok_or(USAGE)?;
    if workflow == "--help" || workflow == "-h" {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let inputs = PathBuf::from(args.next().ok_or(USAGE)?);
    let journal = PathBuf::from(args.next().ok_or(USAGE)?);
    let mut options = BatchOptions::default();
    let mut decisions = None;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--jobs") => options.jobs = number(args.next(), "--jobs")?,
            Some("--limit") => options.limit = Some(number(args.next(), "--limit")?),
            Some("--decisions") if decisions.is_none() => {
                decisions = Some(PathBuf::from(args.next().ok_or(USAGE)?))
            }
            Some("--retry-failed") => options.retry_failed = true,
            Some("--retry-interrupted") => options.retry_interrupted = true,
            _ => return Err(USAGE.into()),
        }
    }
    let cases = read(&inputs)?;
    let reviews = decisions
        .as_ref()
        .map(read)
        .transpose()?
        .unwrap_or_default();
    let workflow = load_workflow_file(&PathBuf::from(workflow))
        .map_err(|_| "cannot load workflow, check YAML and environment references")?;
    let engine = Engine::builder()
        .capture_source_yaml(false)
        .build()
        .await
        .map_err(|_| "cannot build engine")?;
    let report = engine
        .run_batch(&workflow, &cases, &reviews, journal, options)
        .await
        .map_err(|e| e.to_string())?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &report).map_err(|e| e.to_string())?;
    out.write_all(b"\n")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())?;
    Ok(ExitCode::from(u8::from(
        report.counts.completed != report.rows.len(),
    )))
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rp-batch: {message}");
            ExitCode::from(2)
        }
    }
}
