//! Compare baseline and candidate workflows on the same labeled inputs.
mod evaluation;

use evaluation::{evaluate, parse_cases, Policy};
use riceprompt_engine::{engine::load_workflow_file, Engine};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "Usage: rp-eval BASELINE.yaml CANDIDATE.yaml CASES.jsonl [--min-pass-percent 0..100] [--max-regressions N] [--report NEW_FILE]
Each JSONL case has an id, input, and checks with a JSON pointer path, expected JSON value and optional critical flag.
The gate requires completed runs, zero failed critical candidate checks, and at least the baseline case pass rate.
The minimum candidate pass rate defaults to 1 percent. The regressed case count is uncapped by default.
Writes JSON to stdout by default. Use --report to keep the report separate from script output. Exit 0 = passed, 1 = blocked, 2 = usage or input error.";

struct Args {
    baseline: PathBuf,
    candidate: PathBuf,
    cases: PathBuf,
    policy: Policy,
    report: Option<PathBuf>,
}

fn arguments(mut args: impl Iterator<Item = OsString>) -> Result<Option<Args>, String> {
    let baseline = args.next().ok_or(USAGE)?;
    if baseline == "--help" || baseline == "-h" {
        return Ok(None);
    }
    let candidate = args.next().ok_or(USAGE)?;
    let cases = args.next().ok_or(USAGE)?;
    let mut policy = Policy::default();
    let mut report = None;
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for {flag:?}"))?;
        if flag == "--report" {
            report = Some(PathBuf::from(value));
            continue;
        }
        let value = value.to_str().ok_or("expected a numeric option value")?;
        match flag.to_str() {
            Some("--min-pass-percent") => {
                policy.min_pass_percent = value
                    .parse::<u8>()
                    .ok()
                    .filter(|n| *n <= 100)
                    .ok_or("--min-pass-percent requires an integer from 0 to 100")?;
            }
            Some("--max-regressions") => {
                policy.max_regressions = Some(
                    value
                        .parse()
                        .map_err(|_| "--max-regressions requires a non-negative integer")?,
                );
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    Ok(Some(Args {
        baseline: baseline.into(),
        candidate: candidate.into(),
        cases: cases.into(),
        policy,
        report,
    }))
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

async fn run() -> Result<ExitCode, String> {
    let Some(args) = arguments(std::env::args_os().skip(1))? else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    let baseline = load_workflow_file(&args.baseline).map_err(|e| e.to_string())?;
    let candidate = load_workflow_file(&args.candidate).map_err(|e| e.to_string())?;
    let cases =
        parse_cases(&read(&args.cases)?).map_err(|e| format!("{}: {e}", args.cases.display()))?;
    let engine = Engine::builder()
        .capture_source_yaml(false)
        .build()
        .await
        .map_err(|e| e.to_string())?;
    let destination: Box<dyn Write> = match args.report {
        Some(path) => Box::new(
            std::fs::File::create_new(&path).map_err(|e| format!("{}: {e}", path.display()))?,
        ),
        None => Box::new(io::stdout()),
    };
    let report = evaluate(&engine, &baseline, &candidate, cases, args.policy).await;
    let mut out = io::BufWriter::new(destination);
    serde_json::to_writer_pretty(&mut out, &report).map_err(|e| e.to_string())?;
    out.write_all(b"\n")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())?;
    Ok(ExitCode::from(u8::from(!report.gate.passed)))
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("rp-eval: {message}");
            ExitCode::from(2)
        }
    }
}
