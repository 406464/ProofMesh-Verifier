//! One lease per invocation. Only an operator-pinned local job may execute.
use pm_executor::{
    verification::{Module, Verifier},
    Limits, TrustedBaseline,
};
use pm_verifier_contract::protocol::{
    is_valid_sha256_hex, ExecutionLease, FailureClass, Outcome, Receipt, Request, SCHEMA_VERSION,
};
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

const DEFAULT_RUNNER_TIMEOUT_SECS: u64 = 60;
const MAX_RUNNER_TIMEOUT_SECS: u64 = 120;
const DEFAULT_RUNNER_OUTPUT_BYTES: usize = 65_536;
const MAX_RUNNER_OUTPUT_BYTES: usize = 262_144;

#[derive(Deserialize)]
#[serde(untagged)]
enum Plan {
    Lean(LeanPlan),
    Runner(RunnerPlan),
}

impl Plan {
    fn request(&self) -> &Request {
        match self {
            Self::Lean(p) => &p.request,
            Self::Runner(p) => &p.request,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LeanPlan {
    request: Request,
    source: String,
    signatures: Vec<String>,
    lean: PathBuf,
    directory: PathBuf,
    revision: String,
    toolchain: String,
    manifest_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerPlan {
    request: Request,
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    input_file: PathBuf,
    #[serde(default = "default_runner_timeout")]
    timeout_secs: u64,
    #[serde(default = "default_runner_output_bytes")]
    max_output_bytes: usize,
}

fn default_runner_timeout() -> u64 {
    DEFAULT_RUNNER_TIMEOUT_SECS
}

fn default_runner_output_bytes() -> usize {
    DEFAULT_RUNNER_OUTPUT_BYTES
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerResult {
    schema_version: u8,
    request_id: String,
    config_sha256: String,
    result_sha256: String,
    outcome: Outcome,
}

#[derive(Deserialize)]
struct Claim {
    lease: ExecutionLease,
    request: Request,
}

fn execute_lean(plan: &LeanPlan) -> (Outcome, Option<FailureClass>) {
    let verifier = Verifier {
        lean: &plan.lean,
        lake: None,
        directory: &plan.directory,
        workspace_lock: &plan.directory.join(".workspace.lock"),
        baseline: TrustedBaseline {
            lean_toolchain: &plan.toolchain,
            lake_manifest_sha256: &plan.manifest_sha256,
            project_revision: &plan.revision,
        },
        memory_mb: 1024,
        threads: 1,
        limits: Limits {
            timeout: Duration::from_secs(60),
            output_bytes: 65536,
            address_space_bytes: 16 << 30,
        },
    };
    let signatures = plan
        .signatures
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let result = verifier.verify(
        &Module {
            source: &plan.source,
            signatures: &signatures,
            allowed_imports: &Default::default(),
            target_module: None,
        },
        &AtomicBool::new(false),
    );
    if result.ok && result.guard_ok && result.compiler_checked {
        (Outcome::Passed, None)
    } else if result.counts_toward_job_outcome() {
        (Outcome::Failed, Some(FailureClass::ProofRejected))
    } else {
        (Outcome::InfraFault, Some(FailureClass::Environment))
    }
}

fn validate_runner_plan(plan: &RunnerPlan, request: &Request) -> bool {
    !request.capability.starts_with("lean4:")
        && plan.program.is_absolute()
        && plan.input_file.is_absolute()
        && (1..=MAX_RUNNER_TIMEOUT_SECS).contains(&plan.timeout_secs)
        && (1024..=MAX_RUNNER_OUTPUT_BYTES).contains(&plan.max_output_bytes)
        && fs::read(&plan.input_file)
            .ok()
            .is_some_and(|data| hex::encode(Sha256::digest(&data)) == request.content_sha256)
}

fn parse_runner_result(bytes: &[u8], request: &Request) -> (Outcome, Option<FailureClass>) {
    let Ok(parsed) = serde_json::from_slice::<RunnerResult>(bytes) else {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    if parsed.schema_version != SCHEMA_VERSION
        || parsed.request_id != request.request_id
        || !is_valid_sha256_hex(&parsed.config_sha256)
        || !is_valid_sha256_hex(&parsed.result_sha256)
    {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    match parsed.outcome {
        Outcome::Passed => (Outcome::Passed, None),
        Outcome::Failed => (Outcome::Failed, Some(FailureClass::ProofRejected)),
        Outcome::InfraFault | Outcome::NotRun => {
            (Outcome::InfraFault, Some(FailureClass::Environment))
        }
    }
}

fn execute_runner(plan: &RunnerPlan) -> (Outcome, Option<FailureClass>) {
    let Ok(job_bytes) = serde_json::to_vec(&plan.request) else {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    let mut child = match Command::new(&plan.program)
        .args(&plan.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return (Outcome::InfraFault, Some(FailureClass::Environment)),
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(&job_bytes).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return (Outcome::InfraFault, Some(FailureClass::Environment));
        }
    }
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    let limit = plan.max_output_bytes;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout.take(limit as u64 + 1).read_to_end(&mut buf).is_ok();
        (ok, buf)
    });
    let deadline = Instant::now() + Duration::from_secs(plan.timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return (Outcome::InfraFault, Some(FailureClass::Timeout));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return (Outcome::InfraFault, Some(FailureClass::Environment));
            }
        }
    };
    let Ok((read_ok, buf)) = reader.join() else {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    if !read_ok {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    if buf.len() > limit {
        return (Outcome::InfraFault, Some(FailureClass::ResourceLimit));
    }
    if !status.is_some_and(|s| s.success()) {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    parse_runner_result(&buf, &plan.request)
}

fn dispatch_plan(plan: Plan, request: &Request) -> (Outcome, Option<FailureClass>) {
    if plan.request() != request {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    match plan {
        Plan::Lean(p)
            if request.capability == "lean4:l1"
                && hex::encode(Sha256::digest(p.source.as_bytes())) == request.content_sha256 =>
        {
            execute_lean(&p)
        }
        Plan::Runner(p) if validate_runner_plan(&p, request) => execute_runner(&p),
        _ => (Outcome::InfraFault, Some(FailureClass::Environment)),
    }
}

pub fn once() -> Result<(), Box<dyn std::error::Error>> {
    let base = reqwest::Url::parse(&env::var("PM_VERIFY_URL")?)?;
    if !(base.scheme() == "https"
        || (base.scheme() == "http" && matches!(base.host_str(), Some("127.0.0.1" | "[::1]"))))
        || base.path() != "/"
        || base.query().is_some()
        || base.fragment().is_some()
        || !base.username().is_empty()
        || base.password().is_some()
    {
        return Err("invalid verifier origin".into());
    }
    let token = env::var("PM_VERIFY_WORKER_TOKEN")?;
    let worker = env::var("PM_VERIFY_WORKER_ID")?;
    let spool = PathBuf::from(env::var_os("PM_VERIFY_PLANS").ok_or("missing plans directory")?);
    if !spool.is_absolute() {
        return Err("absolute plans directory required".into());
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let post = |op: &str| {
        client
            .post(base.join(op).expect("constant endpoint"))
            .bearer_auth(&token)
    };
    let Some(Claim { lease, request }) = post("v1/claim")
        .send()?
        .error_for_status()?
        .json::<Option<Claim>>()?
    else {
        return Ok(());
    };
    lease.validate()?;
    request.validate()?;
    if lease.worker_id != worker || request.request_id != lease.request_id {
        return Err("invalid lease binding".into());
    }
    let file = spool.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(request.request_id.as_bytes()))
    ));
    let plan = fs::read(file)
        .ok()
        .and_then(|data| serde_json::from_slice::<Plan>(&data).ok());
    let (outcome, failure) = match plan {
        Some(p) => dispatch_plan(p, &request),
        None => (Outcome::InfraFault, Some(FailureClass::Environment)),
    };
    let receipt = Receipt::from_request_and_lease(
        &request,
        &lease,
        outcome,
        failure,
        matches!(outcome, Outcome::Passed | Outcome::Failed),
        None,
    );
    post("v1/complete")
        .json(&receipt)
        .send()?
        .error_for_status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_req(capability: &str, content: &[u8]) -> Request {
        Request {
            schema_version: 1,
            request_id: "runner-req-1".into(),
            project_id: "alpha".into(),
            bench_id: "parity-725".into(),
            manifest_version: "0.1.0".into(),
            work_id: "w-1".into(),
            work_version: 1,
            delivery_id: "d-1".into(),
            capability: capability.into(),
            environment_id: "runner-v1".into(),
            content_sha256: hex::encode(Sha256::digest(content)),
        }
    }

    #[test]
    fn runner_plan_rejects_lean4_capabilities_and_digest_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.json");
        fs::write(&input, b"{\"ok\":true}").unwrap();
        let good_req = sample_req("lab725:holdout-check", b"{\"ok\":true}");
        let lean_req = sample_req("lean4:l1", b"{\"ok\":true}");
        let bad_digest_req = sample_req("lab725:holdout-check", b"other");
        let plan = RunnerPlan {
            request: lean_req.clone(),
            program: dir.path().join("runner.sh"),
            args: vec![],
            input_file: input.clone(),
            timeout_secs: 10,
            max_output_bytes: 4096,
        };
        assert!(!validate_runner_plan(&plan, &lean_req));
        assert!(!validate_runner_plan(&plan, &bad_digest_req));
        assert!(validate_runner_plan(&plan, &good_req));
    }

    #[test]
    fn runner_result_validation_enforces_hashes_and_binding() {
        let req = sample_req("lab725:holdout-check", b"payload");
        let digest = "a".repeat(64);
        let ok = json!({
            "schema_version": 1,
            "request_id": req.request_id,
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "passed"
        });
        assert_eq!(
            parse_runner_result(ok.to_string().as_bytes(), &req),
            (Outcome::Passed, None)
        );
        let failed = json!({
            "schema_version": 1,
            "request_id": req.request_id,
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "failed"
        });
        assert_eq!(
            parse_runner_result(failed.to_string().as_bytes(), &req),
            (Outcome::Failed, Some(FailureClass::ProofRejected))
        );
        for bad in [
            json!({"schema_version": 2, "request_id": req.request_id, "config_sha256": digest, "result_sha256": digest, "outcome": "passed"}),
            json!({"schema_version": 1, "request_id": "other", "config_sha256": digest, "result_sha256": digest, "outcome": "passed"}),
            json!({"schema_version": 1, "request_id": req.request_id, "config_sha256": "BAD", "result_sha256": digest, "outcome": "passed"}),
            json!({"schema_version": 1, "request_id": req.request_id, "config_sha256": digest, "result_sha256": digest, "outcome": "not_run"}),
            json!({"schema_version": 1, "request_id": req.request_id, "config_sha256": digest, "result_sha256": digest, "outcome": "passed", "extra": 1}),
        ] {
            assert_eq!(
                parse_runner_result(bad.to_string().as_bytes(), &req),
                (Outcome::InfraFault, Some(FailureClass::Environment))
            );
        }
    }
}
