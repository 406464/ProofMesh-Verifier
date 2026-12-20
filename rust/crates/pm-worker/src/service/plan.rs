//! Local plan loading, validation, Lean 4 verification, and hardened Lab Runner v1 execution.
use super::ServiceConfig;
use pm_executor::{
    verification::{Module, Verifier},
    Limits, TrustedBaseline,
};
use pm_verifier_contract::protocol::{
    is_valid_sha256_hex, FailureClass, Outcome, Request, SCHEMA_VERSION,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const DEFAULT_LEAN_TIMEOUT_SECS: u64 = 60;
const MAX_LEAN_TIMEOUT_SECS: u64 = 600;
const DEFAULT_RUNNER_TIMEOUT_SECS: u64 = 60;
const MAX_RUNNER_TIMEOUT_SECS: u64 = 120;
const DEFAULT_RUNNER_OUTPUT_BYTES: usize = 65_536;
const MAX_RUNNER_OUTPUT_BYTES: usize = 262_144;
const MAX_RUNNER_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PLAN_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RUNNER_ARGS: usize = 64;
const MAX_RUNNER_ARG_BYTES: usize = 4_096;

pub(super) fn is_safe_abs_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Plan {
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
pub(super) struct LeanPlan {
    pub(super) request: Request,
    pub(super) source: String,
    pub(super) signatures: Vec<String>,
    #[serde(default)]
    pub(super) allowed_imports: BTreeSet<String>,
    #[serde(default)]
    pub(super) lake: Option<PathBuf>,
    #[serde(default)]
    pub(super) target_module: Option<String>,
    pub(super) lean: PathBuf,
    pub(super) directory: PathBuf,
    pub(super) revision: String,
    pub(super) toolchain: String,
    pub(super) manifest_sha256: String,
    #[serde(default = "default_lean_timeout")]
    pub(super) timeout_secs: u64,
}

fn default_lean_timeout() -> u64 {
    DEFAULT_LEAN_TIMEOUT_SECS
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunnerPlan {
    pub(super) request: Request,
    pub(super) program: PathBuf,
    #[serde(default)]
    pub(super) args: Vec<String>,
    pub(super) input_file: PathBuf,
    #[serde(default = "default_runner_timeout")]
    pub(super) timeout_secs: u64,
    #[serde(default = "default_runner_output_bytes")]
    pub(super) max_output_bytes: usize,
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

pub(super) fn validate_lean_plan(plan: &LeanPlan, request: &Request, cfg: &ServiceConfig) -> bool {
    matches!(request.capability.as_str(), "lean4:l1" | "lean4:l1-glue")
        && cfg
            .capability
            .as_deref()
            .is_none_or(|c| c == request.capability)
        && cfg
            .environment
            .as_deref()
            .is_none_or(|e| e == request.environment_id)
        && is_safe_abs_path(&plan.lean)
        && is_safe_abs_path(&plan.directory)
        && plan.lake.as_deref().is_none_or(is_safe_abs_path)
        && (1..=MAX_LEAN_TIMEOUT_SECS).contains(&plan.timeout_secs)
        && hex::encode(Sha256::digest(plan.source.as_bytes())) == request.content_sha256
}

fn execute_lean(plan: &LeanPlan, cancel: &AtomicBool) -> (Outcome, Option<FailureClass>) {
    let verifier = Verifier {
        lean: &plan.lean,
        lake: plan.lake.as_deref(),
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
            timeout: Duration::from_secs(plan.timeout_secs),
            output_bytes: 65_536,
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
            allowed_imports: &plan.allowed_imports,
            target_module: plan.target_module.as_deref(),
        },
        cancel,
    );
    if result.ok && result.guard_ok && result.compiler_checked {
        (Outcome::Passed, None)
    } else if result.counts_toward_job_outcome() {
        (Outcome::Failed, Some(FailureClass::ProofRejected))
    } else {
        (Outcome::InfraFault, Some(FailureClass::Environment))
    }
}

fn verify_input_file_digest(path: &Path, expected_sha256: &str) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_RUNNER_INPUT_BYTES {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut reader = file.take(MAX_RUNNER_INPUT_BYTES + 1);
    let mut total = 0u64;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                if total > MAX_RUNNER_INPUT_BYTES {
                    return false;
                }
                hasher.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    hex::encode(hasher.finalize()) == expected_sha256
}

pub(super) fn validate_runner_plan(
    plan: &RunnerPlan,
    request: &Request,
    cfg: &ServiceConfig,
) -> bool {
    !request.capability.starts_with("lean4:")
        && cfg
            .capability
            .as_deref()
            .is_none_or(|c| c == request.capability)
        && cfg
            .environment
            .as_deref()
            .is_none_or(|e| e == request.environment_id)
        && is_safe_abs_path(&plan.program)
        && is_safe_abs_path(&plan.input_file)
        && plan.args.len() <= MAX_RUNNER_ARGS
        && plan
            .args
            .iter()
            .all(|a| a.len() <= MAX_RUNNER_ARG_BYTES && !a.as_bytes().contains(&0))
        && (1..=MAX_RUNNER_TIMEOUT_SECS).contains(&plan.timeout_secs)
        && (1024..=MAX_RUNNER_OUTPUT_BYTES).contains(&plan.max_output_bytes)
        && fs::metadata(&plan.program)
            .ok()
            .is_some_and(|m| m.is_file() && m.mode() & 0o111 != 0 && m.mode() & 0o002 == 0)
        && cfg.runner_allowlist.as_ref().is_none_or(|allowed| {
            fs::canonicalize(&plan.program)
                .ok()
                .is_some_and(|p| allowed.contains(&p))
        })
        && verify_input_file_digest(&plan.input_file, &request.content_sha256)
}

pub(super) fn parse_runner_result(
    bytes: &[u8],
    request: &Request,
) -> (Outcome, Option<FailureClass>) {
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

struct TempWorkDir(PathBuf);

impl TempWorkDir {
    fn create() -> std::io::Result<Self> {
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce)
            .map_err(|_| std::io::Error::other("random generator unavailable"))?;
        let path = env::temp_dir().join(format!("pm-runner-{}", hex::encode(nonce)));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn kill_process_group(child: &mut std::process::Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: child is session/process-group leader created via setsid() and not yet reaped.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn execute_runner(plan: &RunnerPlan, cancel: &AtomicBool) -> (Outcome, Option<FailureClass>) {
    let Ok(job_bytes) = serde_json::to_vec(&plan.request) else {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    let Ok(workdir) = TempWorkDir::create() else {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(&workdir.0)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid(2) is async-signal-safe and isolates child processes in their own group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return (Outcome::InfraFault, Some(FailureClass::Environment)),
    };
    let pgid = child.id() as libc::pid_t;
    if child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(&job_bytes).is_err())
    {
        kill_process_group(&mut child);
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    let Some(stdout) = child.stdout.take() else {
        kill_process_group(&mut child);
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    };
    let limit = plan.max_output_bytes;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let ok = stdout.take(limit as u64 + 1).read_to_end(&mut buf).is_ok();
        let _ = tx.send((ok, buf));
    });
    let deadline = Instant::now() + Duration::from_secs(plan.timeout_secs);
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            kill_process_group(&mut child);
            return (Outcome::InfraFault, Some(FailureClass::Environment));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                kill_process_group(&mut child);
                return (Outcome::InfraFault, Some(FailureClass::Timeout));
            }
            Err(_) => {
                kill_process_group(&mut child);
                return (Outcome::InfraFault, Some(FailureClass::Environment));
            }
        }
    };
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let Ok((read_ok, buf)) = rx.recv_timeout(remaining) else {
        if pgid > 0 {
            // SAFETY: terminate any lingering grandchild still holding stdout open.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGKILL);
            }
        }
        return (Outcome::InfraFault, Some(FailureClass::Timeout));
    };
    if !read_ok {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    if buf.len() > limit {
        return (Outcome::InfraFault, Some(FailureClass::ResourceLimit));
    }
    if !status.success() {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    parse_runner_result(&buf, &plan.request)
}

pub(super) fn load_plan(spool: &Path, request_id: &str) -> Option<Plan> {
    let path = spool.join(format!(
        "{}.json",
        hex::encode(Sha256::digest(request_id.as_bytes()))
    ));
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PLAN_BYTES {
        return None;
    }
    let mut data = Vec::new();
    file.take(MAX_PLAN_BYTES + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > MAX_PLAN_BYTES {
        return None;
    }
    serde_json::from_slice::<Plan>(&data).ok()
}

pub(super) fn dispatch_plan(
    plan: Plan,
    request: &Request,
    cfg: &ServiceConfig,
    cancel: &AtomicBool,
) -> (Outcome, Option<FailureClass>) {
    if plan.request() != request {
        return (Outcome::InfraFault, Some(FailureClass::Environment));
    }
    match plan {
        Plan::Lean(p) if validate_lean_plan(&p, request, cfg) => execute_lean(&p, cancel),
        Plan::Runner(p) if validate_runner_plan(&p, request, cfg) => execute_runner(&p, cancel),
        _ => (Outcome::InfraFault, Some(FailureClass::Environment)),
    }
}
