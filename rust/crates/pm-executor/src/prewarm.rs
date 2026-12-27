//! Feature-flagged prewarmed read-only Mathlib executor backend
//! (`ProofMesh-Verifier#57` Plan C controlled prototype).
//!
//! Security & soundness invariants:
//! - Opt-in only: callers must explicitly pass a `PrewarmPool` (default
//!   `Verifier::verify` / `Verifier::verify_template` remain unchanged cold
//!   `lean --stdin` paths).
//! - Import soundness: a module is eligible for a prewarmed parent ONLY when
//!   its header import set matches `config.prewarm_imports` exactly and every
//!   import line is a clean, uncommented single-line `import <mod>` statement.
//!   Non-matching files (e.g. `import Init` only, or extra project imports)
//!   route directly to cold `lean --stdin` so extra libraries are never
//!   silently exposed.
//! - Line-number preservation: preloaded `import` lines are replaced with empty
//!   lines rather than removed so `<stdin>:L:C` diagnostics match cold Lean.
//! - Verdict parity: frozen bindings, `#print axioms`, template sentinel,
//!   version marker verification, `sorry` detection, and OOM/signal failure
//!   classification reuse the exact `probe.rs` logic.
//! - Sandbox policy parity: until PR 2 implements verifiable Bubblewrap /
//!   namespace isolation inside the supervisor, only `SandboxPolicy::Direct`
//!   routes through prewarm; `SandboxPolicy::Bubblewrap` stays on the full
//!   cold `bwrap` path so isolation is never downgraded.
//! - Isolation & self-healing: supervisor runs in its own single-threaded
//!   process group (`LEAN_NUM_THREADS=0`, `parent_threads == 1` verified on
//!   handshake); any baseline mismatch, crash, missing `child_isolated`
//!   attestation, protocol anomaly, timeout, or cancellation kills the parent
//!   and rebuilds cleanly.

pub mod protocol;
pub mod supervisor;

use crate::guard;
use crate::probe::{
    self, audit_axiom_reports, has_source_error, insert_frozen_bindings, remap_stdin_lines,
    valid_declaration, Audit,
};
use crate::probe_classify::{resource_failure_code, MEMORY_LIMIT};
use crate::{LeanProbe, Limits, ProbeOutcome, SandboxPolicy};
use pm_verifier_domain::ExecutionClass;
use protocol::{BaselinePin, ResponseStatus, VerifyRequest, VerifyResponse};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use supervisor::{DispatchResult, PoolRuntime, ProcessSessionFactory, SessionFactory, SessionKey};

pub use supervisor::PrewarmStats;

pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_REQUESTS_PER_PARENT: u64 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrewarmConfig {
    /// Absolute path to the dedicated single-threaded prewarm supervisor binary.
    pub supervisor_bin: PathBuf,
    /// Canonical module imports preloaded by the warmup parent (e.g. `["Mathlib"]`).
    pub prewarm_imports: Vec<String>,
    /// Maximum time allowed for the parent to load `prewarm_imports` and emit `ready`.
    pub startup_timeout: Duration,
    /// Recycle the warmup parent cleanly after this many requests (`0` = unlimited).
    pub max_requests_per_parent: u64,
    /// When `true` (recommended during controlled rollout), supervisor startup
    /// failures, crashes, or protocol anomalies transparently fall back to cold
    /// `lean --stdin` instead of failing the job as `EnvFault`.
    pub fallback_to_cold: bool,
}

impl PrewarmConfig {
    pub fn normalized(mut self) -> Result<Self, &'static str> {
        if !self.supervisor_bin.is_absolute() {
            return Err("prewarm supervisor_bin must be an absolute path");
        }
        if self.prewarm_imports.is_empty() || self.prewarm_imports.len() > 64 {
            return Err("prewarm_imports must contain 1..=64 valid module names");
        }
        if self
            .prewarm_imports
            .iter()
            .any(|name| name.is_empty() || !name.is_ascii() || !valid_declaration(name))
        {
            return Err("prewarm_imports contains an invalid module name");
        }
        self.prewarm_imports.sort();
        self.prewarm_imports.dedup();
        if self.startup_timeout.is_zero() {
            return Err("prewarm startup_timeout must be positive");
        }
        Ok(self)
    }
}

#[derive(Clone)]
pub struct PrewarmPool {
    runtime: Arc<PoolRuntime>,
}

impl PrewarmPool {
    pub fn new(config: PrewarmConfig) -> Result<Self, &'static str> {
        let normalized = config.normalized()?;
        Ok(Self {
            runtime: Arc::new(PoolRuntime::new(
                normalized,
                Box::new(ProcessSessionFactory),
            )),
        })
    }

    /// Construct a pool with a custom `SessionFactory` (for deterministic
    /// cross-platform testing of protocol, crash recovery, and verdict parity).
    pub fn with_factory(
        config: PrewarmConfig,
        factory: Box<dyn SessionFactory>,
    ) -> Result<Self, &'static str> {
        let normalized = config.normalized()?;
        Ok(Self {
            runtime: Arc::new(PoolRuntime::new(normalized, factory)),
        })
    }

    pub fn config(&self) -> &PrewarmConfig {
        self.runtime.config()
    }

    pub fn stats(&self) -> PrewarmStats {
        self.runtime.stats()
    }

    pub fn shutdown(&self) {
        self.runtime.shutdown();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_execute_targets(
        &self,
        probe: &LeanProbe<'_>,
        limits: Limits,
        cancelled: &AtomicBool,
        expected_version: &str,
        baseline: &crate::TrustedBaseline<'_>,
        audit: Audit<'_>,
        frozen_checks: &[(&str, String)],
        lean_path: Option<&OsStr>,
        sandbox: &SandboxPolicy,
    ) -> Option<(ProbeOutcome, Option<u64>)> {
        let targets = match audit {
            Audit::Strict(names) => names,
            Audit::Template => &[],
        };
        if !probe.lean.is_absolute()
            || probe.memory_mb == 0
            || probe.threads == 0
            || (matches!(audit, Audit::Strict(_)) && targets.is_empty())
            || targets.iter().any(|name| !valid_declaration(name))
        {
            return Some((
                ProbeOutcome::Failed {
                    class: ExecutionClass::EnvFault,
                    diagnostic: "invalid probe configuration".into(),
                },
                None,
            ));
        }

        // Never downgrade a caller that requested Bubblewrap isolation: keep
        // Bubblewrap requests on the full cold `bwrap` path until PR 2
        // implements verifiable namespace isolation inside the supervisor.
        let readonly_stdin = match sandbox {
            SandboxPolicy::Direct { readonly_stdin } => *readonly_stdin,
            SandboxPolicy::Bubblewrap { .. } => {
                self.runtime.record_cold_fallback();
                return None;
            }
        };

        // Only route through prewarm when the module's header imports match
        // `prewarm_imports` exactly and can be stripped cleanly line-for-line.
        let stripped_source =
            match strip_exact_prewarm_imports(probe.source, &self.config().prewarm_imports) {
                Some(s) => s,
                None => {
                    self.runtime.record_cold_fallback();
                    return None;
                }
            };

        let (mut wrapped, insert_after_line, injected_lines) =
            insert_frozen_bindings(&stripped_source, frozen_checks);
        if !frozen_checks.is_empty() {
            wrapped.push_str(
                "section\nset_option linter.unusedVariables false\nset_option linter.deprecated false\n",
            );
            for (idx, (target, _)) in frozen_checks.iter().enumerate() {
                wrapped.push_str(&format!(
                    "example : proofMeshExecutorExpectedType_{idx} := @{target}\n"
                ));
            }
            wrapped.push_str("end\n");
        }
        for name in targets {
            wrapped.push_str("#print axioms ");
            wrapped.push_str(name);
            wrapped.push('\n');
        }
        if matches!(audit, Audit::Template) {
            wrapped.push_str("#check \"ProofMeshBenchmarkLeanStarted\"\n");
        }
        wrapped.push_str("#eval IO.println (\"ProofMeshSelfcheckLean:\" ++ Lean.versionString)\n");

        let lean_path_sha256 = hash_os_str(lean_path);
        let key = SessionKey {
            directory: probe.directory.to_path_buf(),
            lean_toolchain: baseline.lean_toolchain.to_owned(),
            lake_manifest_sha256: baseline.lake_manifest_sha256.to_owned(),
            project_revision: baseline.project_revision.to_owned(),
            lean_path_sha256,
            prewarm_imports: self.config().prewarm_imports.clone(),
        };
        let pin = BaselinePin {
            expected_lean_version: expected_version.to_owned(),
            lean_toolchain: baseline.lean_toolchain.to_owned(),
            lake_manifest_sha256: baseline.lake_manifest_sha256.to_owned(),
            project_revision: baseline.project_revision.to_owned(),
            prewarm_imports: self.config().prewarm_imports.clone(),
        };
        let req = VerifyRequest {
            request_id: 0,
            source: wrapped,
            memory_mb: probe.memory_mb,
            threads: probe.threads,
            timeout_ms: limits.timeout.as_millis().min(u128::from(u64::MAX)) as u64,
            output_bytes: limits.output_bytes,
            readonly_stdin,
        };

        match self.runtime.run_request(
            key,
            probe.directory,
            lean_path,
            &pin,
            req,
            limits.timeout,
            cancelled,
        ) {
            DispatchResult::Cancelled => Some((
                ProbeOutcome::Failed {
                    class: ExecutionClass::Transport,
                    diagnostic: "probe cancelled".into(),
                },
                None,
            )),
            DispatchResult::TimedOut => Some((
                ProbeOutcome::Failed {
                    class: ExecutionClass::ResourceLimit,
                    diagnostic: "probe exceeded its time budget".into(),
                },
                None,
            )),
            DispatchResult::FallbackToCold(reason) => {
                if self.config().fallback_to_cold {
                    None
                } else {
                    Some((
                        ProbeOutcome::Failed {
                            class: ExecutionClass::EnvFault,
                            diagnostic: reason,
                        },
                        None,
                    ))
                }
            }
            DispatchResult::Response(resp) => {
                let peak_rss = resp.peak_rss_kb;
                let outcome = evaluate_prewarm_response(
                    &resp,
                    expected_version,
                    audit,
                    insert_after_line,
                    injected_lines,
                    limits.output_bytes,
                );
                Some((outcome, peak_rss))
            }
        }
    }
}

/// Checks whether `source` is eligible for a parent prewarmed with
/// `prewarm_imports` (sorted, non-empty).
///
/// If eligible, returns a transformed source where every leading `import <mod>`
/// line is replaced by an empty line (preserving exact 1-based line numbers for
/// `<stdin>:L:C` diagnostics and frozen-binding insertion).
/// Returns `None` if imports do not match `prewarm_imports` exactly or if any
/// import line contains comments or unexpected trailing tokens (fail-closed to
/// cold `lean --stdin`).
pub fn strip_exact_prewarm_imports(source: &str, prewarm_imports: &[String]) -> Option<String> {
    if prewarm_imports.is_empty() {
        return None;
    }
    let header =
        guard::check_import_header(source, None, None, guard::MAX_COMMUNITY_IMPORTS).ok()?;
    if !header.errors.is_empty() || header.imports.is_empty() {
        return None;
    }
    let expected: BTreeSet<&str> = prewarm_imports.iter().map(String::as_str).collect();
    let actual: BTreeSet<&str> = header.imports.iter().map(String::as_str).collect();
    if actual != expected {
        return None;
    }

    let (masked, line_depths) = guard::mask_comments_with_line_depths(source)?;
    let raw_lines: Vec<&str> = source.split_inclusive('\n').collect();
    let masked_lines: Vec<&str> = masked.split('\n').collect();
    let mut out = String::with_capacity(source.len());
    let mut in_header = true;
    let mut stripped_count = 0usize;

    for (idx, raw_chunk) in raw_lines.iter().enumerate() {
        if !in_header {
            out.push_str(raw_chunk);
            continue;
        }
        let depth = *line_depths.get(idx)?;
        let vis = masked_lines.get(idx).copied().unwrap_or("").trim();
        if vis.is_empty() {
            out.push_str(raw_chunk);
            continue;
        }
        if vis
            .strip_prefix("import")
            .is_some_and(|rest| rest.starts_with([' ', '\t']))
        {
            // Refuse to strip if a comment or extra content shares this line.
            if depth != 0 {
                return None;
            }
            let raw_trimmed = raw_chunk.trim_end_matches(['\r', '\n']).trim();
            let mut parts = raw_trimmed.split_whitespace();
            if parts.next() != Some("import") {
                return None;
            }
            let mut mods_on_line = 0usize;
            for name in parts {
                if !expected.contains(name) {
                    return None;
                }
                mods_on_line += 1;
            }
            if mods_on_line == 0 {
                return None;
            }
            stripped_count += mods_on_line;
            if raw_chunk.ends_with('\n') {
                out.push('\n');
            }
        } else {
            in_header = false;
            out.push_str(raw_chunk);
        }
    }

    if stripped_count != header.imports.len() {
        return None;
    }
    Some(out)
}

pub(crate) fn evaluate_prewarm_response(
    resp: &VerifyResponse,
    expected_version: &str,
    audit: Audit<'_>,
    insert_after_line: usize,
    injected_lines: usize,
    output_bytes: usize,
) -> ProbeOutcome {
    let fail = |class, diagnostic| ProbeOutcome::Failed { class, diagnostic };
    let diagnostic = remap_stdin_lines(&resp.diagnostic, insert_after_line, injected_lines);
    let mut version_measurements = diagnostic
        .lines()
        .filter_map(|line| line.strip_prefix("ProofMeshSelfcheckLean:"));
    let first_version = version_measurements.next();
    let duplicate_version = version_measurements.next().is_some();
    let version_matches = first_version == Some(expected_version) && !duplicate_version;

    match resp.status {
        ResponseStatus::Cancelled => fail(ExecutionClass::Transport, "probe cancelled".into()),
        ResponseStatus::TimedOut => fail(
            ExecutionClass::ResourceLimit,
            "probe exceeded its time budget".into(),
        ),
        ResponseStatus::OutputLimit => fail(
            ExecutionClass::ResourceLimit,
            "probe exceeded its diagnostic budget".into(),
        ),
        ResponseStatus::InternalError => fail(
            ExecutionClass::EnvFault,
            if diagnostic.is_empty() {
                "prewarm supervisor internal error".into()
            } else {
                diagnostic
            },
        ),
        ResponseStatus::Exited => {
            let code = resp.effective_exit_code();
            let success = resp.exit_code == Some(0) && resp.signal.is_none();
            if !success {
                if let Some(reason) = resource_failure_code(code, &diagnostic) {
                    return fail(
                        ExecutionClass::ResourceLimit,
                        if diagnostic.is_empty() {
                            reason.into()
                        } else if reason == MEMORY_LIMIT {
                            let mut message = format!("{reason}\n{diagnostic}");
                            let mut end = output_bytes.min(message.len());
                            while !message.is_char_boundary(end) {
                                end -= 1;
                            }
                            message.truncate(end);
                            message
                        } else {
                            diagnostic
                        },
                    );
                }
                let class = if code == Some(1) && has_source_error(&diagnostic) {
                    // In prewarm mode the parent already proved `expected_version`
                    // on handshake, and a source error before `#eval` may prevent
                    // the tail marker from running. If a marker WAS emitted, it
                    // must still match `expected_version` with no duplicates.
                    if first_version.is_some() && !version_matches {
                        return fail(
                            ExecutionClass::EnvFault,
                            "resolved Lean version does not match the pinned verifier baseline"
                                .into(),
                        );
                    }
                    ExecutionClass::LeanDiag
                } else {
                    ExecutionClass::EnvFault
                };
                return fail(
                    class,
                    if diagnostic.is_empty() {
                        match (resp.exit_code, resp.signal) {
                            (_, Some(sig)) => format!("compiler process killed by signal {sig}"),
                            (Some(c), None) => format!("compiler process exited with code {c}"),
                            (None, None) => "compiler process terminated unexpectedly".into(),
                        }
                    } else {
                        diagnostic
                    },
                );
            }

            if !version_matches {
                return fail(
                    ExecutionClass::EnvFault,
                    "resolved Lean version does not match the pinned verifier baseline".into(),
                );
            }
            if has_source_error(&diagnostic) {
                return fail(
                    ExecutionClass::EnvFault,
                    "compiler returned success with source errors".into(),
                );
            }
            if matches!(audit, Audit::Template) {
                let count = diagnostic
                    .lines()
                    .filter(|line| *line == "\"ProofMeshBenchmarkLeanStarted\" : String")
                    .count();
                return if count == 1 {
                    ProbeOutcome::Checked
                } else {
                    fail(
                        ExecutionClass::EnvFault,
                        "missing or ambiguous Lean template evidence".into(),
                    )
                };
            }
            if diagnostic.lines().any(|line| {
                line.contains("declaration uses 'sorry'")
                    || line.contains("declaration uses `sorry`")
            }) {
                return fail(ExecutionClass::LeanDiag, diagnostic);
            }
            let targets = match audit {
                Audit::Strict(names) => names,
                Audit::Template => &[],
            };
            audit_axiom_reports(&diagnostic, targets, true)
        }
    }
}

fn hash_os_str(value: Option<&OsStr>) -> String {
    let mut hasher = Sha256::new();
    if let Some(v) = value {
        hasher.update(v.to_string_lossy().as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

#[allow(dead_code)]
fn _assert_probe_imports() {
    let _ = probe::valid_declaration("Mathlib");
}
