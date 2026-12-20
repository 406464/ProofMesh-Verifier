//! One lease per invocation. Only an operator-pinned local job may execute.
use pm_executor::{
    verification::{Module, Verifier},
    Limits, TrustedBaseline,
};
use pm_verifier_contract::protocol::{ExecutionLease, FailureClass, Outcome, Receipt, Request};
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf, sync::atomic::AtomicBool, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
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
struct Claim {
    lease: ExecutionLease,
    request: Request,
}

fn execute(plan: &Plan) -> (Outcome, Option<FailureClass>) {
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
        Some(p)
            if p.request == request
                && request.capability == "lean4:l1"
                && hex::encode(Sha256::digest(p.source.as_bytes())) == request.content_sha256 =>
        {
            execute(&p)
        }
        _ => (Outcome::InfraFault, Some(FailureClass::Environment)),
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
