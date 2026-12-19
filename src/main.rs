use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use pm_verifier_contract::{queue::VerifierQueue, Receipt, Request, SCHEMA_VERSION};
use serde_json::{json, Value};

fn read_stdin() -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    if io::stdin().take(16385).read_to_end(&mut bytes).is_ok() && bytes.len() <= 16384 {
        Some(bytes)
    } else {
        None
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn flag_present(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

fn require_flag(args: &[String], name: &str) -> Result<String, String> {
    flag(args, name).ok_or_else(|| format!("{name} is required"))
}

fn require_i64(args: &[String], name: &str) -> Result<i64, String> {
    require_flag(args, name)?
        .parse::<i64>()
        .map_err(|_| format!("{name} must be an integer"))
}

fn open_queue(args: &[String]) -> Result<VerifierQueue, String> {
    let dir = require_flag(args, "--state-dir")?;
    let mut queue = VerifierQueue::open(&PathBuf::from(dir)).map_err(|e| e.to_string())?;
    let mut config = queue.config().clone();
    let mut changed = false;
    if let Some(ttl) = flag(args, "--lease-ttl") {
        config.lease_ttl = ttl
            .parse::<i64>()
            .map_err(|_| "--lease-ttl must be an integer".to_string())?;
        changed = true;
    }
    if flag_present(args, "--trusted-executor") {
        // Explicit controlled-executor simulation only; absent by default.
        config.trusted_executor = flag(args, "--trusted-executor");
        changed = true;
    }
    if flag_present(args, "--offline-only") {
        config.trusted_executor = None;
        changed = true;
    }
    if changed {
        queue.set_config(config);
    }
    Ok(queue)
}

fn persist(queue: &VerifierQueue) -> Result<(), String> {
    queue.save().map_err(|e| e.to_string())
}

fn cmd_enqueue(args: &[String]) -> Result<Value, String> {
    let now = require_i64(args, "--now")?;
    let bytes = read_stdin().ok_or_else(|| "input must be <= 16384 bytes".to_string())?;
    let request: Request =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid request: {e}"))?;
    let mut queue = open_queue(args)?;
    let outcome = queue.enqueue(request, now).map_err(|e| e.to_string())?;
    persist(&queue)?;
    serde_json::to_value(outcome).map_err(|e| e.to_string())
}

fn cmd_claim(args: &[String]) -> Result<Value, String> {
    let now = require_i64(args, "--now")?;
    let worker = require_flag(args, "--worker")?;
    let mut queue = open_queue(args)?;
    let claim = queue.claim(&worker, now).map_err(|e| e.to_string())?;
    persist(&queue)?;
    match claim {
        Some(claim) => serde_json::to_value(claim).map_err(|e| e.to_string()),
        None => Ok(json!({"result": "none"})),
    }
}

fn cmd_renew(args: &[String]) -> Result<Value, String> {
    let now = require_i64(args, "--now")?;
    let worker = require_flag(args, "--worker")?;
    let lease_id = require_flag(args, "--lease-id")?;
    let epoch = require_flag(args, "--epoch")?
        .parse::<u64>()
        .map_err(|_| "--epoch must be an unsigned integer".to_string())?;
    let mut queue = open_queue(args)?;
    let lease = queue
        .renew(&worker, &lease_id, epoch, now)
        .map_err(|e| e.to_string())?;
    persist(&queue)?;
    serde_json::to_value(lease).map_err(|e| e.to_string())
}

fn cmd_complete(args: &[String]) -> Result<Value, String> {
    let now = require_i64(args, "--now")?;
    let bytes = read_stdin().ok_or_else(|| "input must be <= 16384 bytes".to_string())?;
    let receipt: Receipt =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid receipt: {e}"))?;
    let mut queue = open_queue(args)?;
    let outcome = queue.complete(&receipt, now).map_err(|e| e.to_string())?;
    persist(&queue)?;
    serde_json::to_value(outcome).map_err(|e| e.to_string())
}

fn cmd_query(args: &[String]) -> Result<Value, String> {
    let request_id = require_flag(args, "--request-id")?;
    let queue = open_queue(args)?;
    let view = queue.query(&request_id).map_err(|e| e.to_string())?;
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn cmd_reap(args: &[String]) -> Result<Value, String> {
    let now = require_i64(args, "--now")?;
    let mut queue = open_queue(args)?;
    let requeued = queue.reap(now);
    persist(&queue)?;
    Ok(json!({"requeued": requeued}))
}

fn preview_mode() -> ExitCode {
    if let Some(bytes) = read_stdin() {
        if let Some(result) = pm_verifier_contract::preview(&bytes) {
            println!("{result}");
            return ExitCode::SUCCESS;
        }
    }
    eprintln!("invalid input");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        return preview_mode();
    };
    let rest = &args[1..];
    let outcome = match command.as_str() {
        "enqueue" => cmd_enqueue(rest),
        "claim" => cmd_claim(rest),
        "renew" => cmd_renew(rest),
        "complete" => cmd_complete(rest),
        "query" => cmd_query(rest),
        "reap" => cmd_reap(rest),
        other => {
            return {
                eprintln!("unknown command {other}");
                ExitCode::FAILURE
            }
        }
    };
    match outcome {
        Ok(value) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            println!(
                "{}",
                json!({"error": message, "schema_version": SCHEMA_VERSION})
            );
            ExitCode::FAILURE
        }
    }
}
