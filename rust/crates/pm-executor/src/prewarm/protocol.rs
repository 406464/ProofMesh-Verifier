//! Versioned NDJSON IPC protocol between `pm-executor` and the isolated
//! single-threaded Lean 4 prewarm supervisor (`ProofMesh-Verifier#57` Plan C).
//!
//! Uses `serde_json::Value` directly so `pm-executor` requires zero additional
//! crate dependencies (`Cargo.lock` stays untouched).

use crate::probe::valid_declaration;
use serde_json::{json, Value};

pub const PROTOCOL_SCHEMA_VERSION: u64 = 1;
pub const MAX_READY_BANNER_BYTES: usize = 16 * 1024;
pub const MAX_IPC_OVERHEAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselinePin {
    pub expected_lean_version: String,
    pub lean_toolchain: String,
    pub lake_manifest_sha256: String,
    pub project_revision: String,
    pub prewarm_imports: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyBanner {
    pub lean_version: String,
    pub lean_toolchain: String,
    pub lake_manifest_sha256: String,
    pub project_revision: String,
    pub prewarm_imports: Vec<String>,
    pub parent_pid: u32,
    /// Must be `1` before any `fork()` to uphold the Lean 4.36.0 fork safety
    /// invariant (zero active Lean worker threads in the warmup parent).
    pub parent_threads: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyRequest {
    pub request_id: u64,
    pub source: String,
    pub memory_mb: u32,
    pub threads: u16,
    pub timeout_ms: u64,
    pub output_bytes: usize,
    pub readonly_stdin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseStatus {
    Exited,
    TimedOut,
    OutputLimit,
    Cancelled,
    InternalError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResponse {
    pub request_id: u64,
    pub status: ResponseStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub diagnostic: String,
    pub elapsed_ms: u64,
    pub peak_rss_kb: Option<u64>,
    /// Supervisor attestation that the forked child ran inside an isolated
    /// `0700` work dir with `umask(077)`, `PR_SET_DUMPABLE=0`,
    /// `PR_SET_NO_NEW_PRIVS`, `RLIMIT_CORE=0`, and clean process-group reap.
    pub child_isolated: bool,
}

impl VerifyResponse {
    /// Combined exit/signal code matching `probe::resource_failure_code`
    /// (`128 + signal` when killed by a Unix signal).
    pub fn effective_exit_code(&self) -> Option<i32> {
        self.exit_code
            .or_else(|| self.signal.map(|sig| 128i32.saturating_add(sig)))
    }
}

pub fn encode_verify_request(req: &VerifyRequest) -> String {
    let mut line = json!({
        "schema": PROTOCOL_SCHEMA_VERSION,
        "type": "verify",
        "request_id": req.request_id,
        "source": req.source,
        "memory_mb": req.memory_mb,
        "threads": req.threads,
        "timeout_ms": req.timeout_ms,
        "output_bytes": req.output_bytes,
        "readonly_stdin": req.readonly_stdin,
    })
    .to_string();
    line.push('\n');
    line
}

pub fn parse_ready_banner(line: &str) -> Result<ReadyBanner, String> {
    let val: Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("invalid ready banner JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "ready banner must be a JSON object".to_owned())?;
    if obj.get("schema").and_then(Value::as_u64) != Some(PROTOCOL_SCHEMA_VERSION) {
        return Err("unsupported prewarm protocol schema version".into());
    }
    if obj.get("type").and_then(Value::as_str) != Some("ready") {
        return Err("expected prewarm ready banner".into());
    }
    let req_str = |k: &str| -> Result<String, String> {
        obj.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("ready banner missing {k}"))
    };
    let raw_imports = obj
        .get("prewarm_imports")
        .and_then(Value::as_array)
        .ok_or_else(|| "ready banner missing prewarm_imports".to_owned())?;
    let mut prewarm_imports = Vec::with_capacity(raw_imports.len());
    for item in raw_imports {
        let name = item
            .as_str()
            .filter(|s| !s.is_empty() && valid_declaration(s))
            .ok_or_else(|| "ready banner contains invalid prewarm import".to_owned())?;
        prewarm_imports.push(name.to_owned());
    }
    prewarm_imports.sort();
    prewarm_imports.dedup();
    let parent_pid = obj
        .get("parent_pid")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "ready banner missing valid parent_pid".to_owned())?;
    let parent_threads = obj
        .get("parent_threads")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "ready banner missing parent_threads".to_owned())?;

    Ok(ReadyBanner {
        lean_version: req_str("lean_version")?,
        lean_toolchain: req_str("lean_toolchain")?,
        lake_manifest_sha256: req_str("lake_manifest_sha256")?,
        project_revision: req_str("project_revision")?,
        prewarm_imports,
        parent_pid,
        parent_threads,
    })
}

/// Validates that the supervisor's `ReadyBanner` matches every pinned baseline
/// field AND confirms the Lean 4.36.0 single-threaded pre-`fork()` invariant.
pub fn validate_ready_banner(banner: &ReadyBanner, expected: &BaselinePin) -> Result<(), String> {
    if banner.parent_threads != 1 {
        return Err(format!(
            "prewarm parent is not single-threaded before fork (parent_threads={})",
            banner.parent_threads
        ));
    }
    if banner.lean_version != expected.expected_lean_version {
        return Err(format!(
            "prewarm Lean version mismatch: expected {}, got {}",
            expected.expected_lean_version, banner.lean_version
        ));
    }
    if banner.lean_toolchain != expected.lean_toolchain {
        return Err("prewarm lean_toolchain does not match pinned baseline".into());
    }
    if banner.lake_manifest_sha256 != expected.lake_manifest_sha256 {
        return Err("prewarm lake_manifest_sha256 does not match pinned baseline".into());
    }
    if banner.project_revision != expected.project_revision {
        return Err("prewarm project_revision does not match pinned baseline".into());
    }
    if banner.prewarm_imports != expected.prewarm_imports {
        return Err("prewarm imports do not match configured allowlist".into());
    }
    Ok(())
}

pub fn parse_verify_response(line: &str) -> Result<VerifyResponse, String> {
    let val: Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("invalid verify response JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "verify response must be a JSON object".to_owned())?;
    if obj.get("schema").and_then(Value::as_u64) != Some(PROTOCOL_SCHEMA_VERSION) {
        return Err("unsupported prewarm response schema version".into());
    }
    if obj.get("type").and_then(Value::as_str) != Some("result") {
        return Err("expected prewarm result frame".into());
    }
    let request_id = obj
        .get("request_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "verify response missing request_id".to_owned())?;
    let status = match obj.get("status").and_then(Value::as_str) {
        Some("exited") => ResponseStatus::Exited,
        Some("timed_out") => ResponseStatus::TimedOut,
        Some("output_limit") => ResponseStatus::OutputLimit,
        Some("cancelled") => ResponseStatus::Cancelled,
        Some("internal_error") => ResponseStatus::InternalError,
        other => return Err(format!("invalid verify response status: {other:?}")),
    };
    let exit_code = match obj.get("exit_code") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| "invalid exit_code in verify response".to_owned())?,
        ),
    };
    let signal = match obj.get("signal") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|&s| s > 0)
                .ok_or_else(|| "invalid signal in verify response".to_owned())?,
        ),
    };
    let diagnostic = obj
        .get("diagnostic")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let elapsed_ms = obj.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0);
    let peak_rss_kb = match obj.get("peak_rss_kb") {
        None | Some(Value::Null) => None,
        Some(v) => v.as_u64().filter(|&kb| kb > 0),
    };
    let child_isolated = obj
        .get("child_isolated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(VerifyResponse {
        request_id,
        status,
        exit_code,
        signal,
        diagnostic,
        elapsed_ms,
        peak_rss_kb,
        child_isolated,
    })
}

pub fn max_response_frame_bytes(output_bytes: usize) -> usize {
    output_bytes
        .saturating_mul(2)
        .saturating_add(MAX_IPC_OVERHEAD_BYTES)
}
