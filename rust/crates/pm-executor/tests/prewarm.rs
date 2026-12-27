//! Cross-platform integration tests for `pm_executor::prewarm`
//! (`ProofMesh-Verifier#57` Plan C controlled prototype).

use pm_executor::prewarm::protocol::{
    encode_verify_request, parse_ready_banner, parse_verify_response, validate_ready_banner,
    BaselinePin, ReadyBanner, ResponseStatus, VerifyRequest, VerifyResponse,
};
use pm_executor::prewarm::supervisor::{PrewarmSession, SessionError, SessionFactory, SpawnSpec};
use pm_executor::prewarm::{strip_exact_prewarm_imports, PrewarmConfig, PrewarmPool};
use pm_executor::verification::{Module, Verifier};
use pm_executor::{Limits, SandboxPolicy, TrustedBaseline, UNLIMITED_ADDRESS_SPACE};
use pm_verifier_domain::ExecutionClass;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct WorkspaceFixture {
    dir: PathBuf,
    manifest_sha: String,
    revision: String,
    lock_path: PathBuf,
    lean_bin: PathBuf,
}

impl WorkspaceFixture {
    fn create(tag: &str) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "pm-prewarm-test-{tag}-{}-{seq}",
            std::process::id(),
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let manifest_bytes = b"{\"version\":7,\"packages\":[]}\n";
        let manifest_sha = format!("{:x}", Sha256::digest(manifest_bytes));
        let revision = "a".repeat(40);
        fs::write(base.join("lean-toolchain"), "leanprover/lean4:v4.36.0\n").unwrap();
        fs::write(base.join("lake-manifest.json"), manifest_bytes).unwrap();
        fs::write(base.join(".proofmesh-revision"), format!("{revision}\n")).unwrap();
        let lock_path = base.join(".workspace.lock");
        let lean_bin = base.join("fake-lean");
        Self {
            dir: base,
            manifest_sha,
            revision,
            lock_path,
            lean_bin,
        }
    }

    fn verifier(&self) -> Verifier<'_> {
        Verifier {
            lean: &self.lean_bin,
            lake: None,
            directory: &self.dir,
            baseline: TrustedBaseline {
                lean_toolchain: "leanprover/lean4:v4.36.0",
                lake_manifest_sha256: &self.manifest_sha,
                project_revision: &self.revision,
            },
            memory_mb: 8192,
            threads: 1,
            limits: Limits {
                timeout: Duration::from_secs(30),
                output_bytes: 65_536,
                address_space_bytes: UNLIMITED_ADDRESS_SPACE,
            },
            workspace_lock: &self.lock_path,
            sandbox: SandboxPolicy::Direct {
                readonly_stdin: true,
            },
        }
    }

    fn ready_banner(&self, parent_pid: u32, parent_threads: u32) -> ReadyBanner {
        ReadyBanner {
            lean_version: "4.36.0".into(),
            lean_toolchain: "leanprover/lean4:v4.36.0".into(),
            lake_manifest_sha256: self.manifest_sha.clone(),
            project_revision: self.revision.clone(),
            prewarm_imports: vec!["Mathlib".into()],
            parent_pid,
            parent_threads,
        }
    }
}

impl Drop for WorkspaceFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

type MockReply = Result<VerifyResponse, SessionError>;

struct ScriptedSession {
    banner: ReadyBanner,
    replies: Arc<Mutex<VecDeque<MockReply>>>,
    seen_sources: Arc<Mutex<Vec<String>>>,
    terminated: Arc<AtomicUsize>,
}

impl PrewarmSession for ScriptedSession {
    fn ready_banner(&self) -> &ReadyBanner {
        &self.banner
    }

    fn execute(
        &mut self,
        req: &VerifyRequest,
        _deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<VerifyResponse, SessionError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(SessionError::Cancelled);
        }
        self.seen_sources.lock().unwrap().push(req.source.clone());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(SessionError::Broken("no scripted reply left".into())));
        reply.map(|mut r| {
            if r.request_id == 0 {
                r.request_id = req.request_id;
            }
            r
        })
    }

    fn terminate(&mut self) {
        self.terminated.fetch_add(1, Ordering::SeqCst);
    }
}

struct ScriptedFactory {
    banners: Mutex<VecDeque<Result<ReadyBanner, SessionError>>>,
    replies: Arc<Mutex<VecDeque<MockReply>>>,
    seen_sources: Arc<Mutex<Vec<String>>>,
    spawns: Arc<AtomicUsize>,
    terminated: Arc<AtomicUsize>,
}

impl SessionFactory for ScriptedFactory {
    fn spawn(
        &self,
        _spec: &SpawnSpec<'_>,
        cancelled: &AtomicBool,
    ) -> Result<Box<dyn PrewarmSession>, SessionError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(SessionError::Cancelled);
        }
        self.spawns.fetch_add(1, Ordering::SeqCst);
        let banner = self
            .banners
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(SessionError::Broken("no scripted banner".into())))?;
        Ok(Box::new(ScriptedSession {
            banner,
            replies: Arc::clone(&self.replies),
            seen_sources: Arc::clone(&self.seen_sources),
            terminated: Arc::clone(&self.terminated),
        }))
    }
}

fn abs_supervisor_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\opt\proofmesh\pm-lean-prewarm")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/opt/proofmesh/pm-lean-prewarm")
    }
}

fn base_config(fallback_to_cold: bool, max_requests_per_parent: u64) -> PrewarmConfig {
    PrewarmConfig {
        supervisor_bin: abs_supervisor_path(),
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_secs(10),
        max_requests_per_parent,
        fallback_to_cold,
    }
}

#[test]
fn eligibility_matches_exact_imports_and_preserves_line_numbers() {
    let prewarm = vec!["Mathlib".to_owned()];

    // Exact match: import line becomes blank line, preserving line count.
    let ok_src = "import Mathlib\n\ntheorem demo : 1 + 1 = 2 := by decide\n";
    let stripped = strip_exact_prewarm_imports(ok_src, &prewarm).expect("should be eligible");
    assert_eq!(stripped, "\n\ntheorem demo : 1 + 1 = 2 := by decide\n");
    assert_eq!(stripped.lines().count(), ok_src.lines().count());

    // Non-Mathlib file MUST NOT run in a Mathlib-prewarmed parent.
    let init_only = "import Init\ntheorem demo : True := trivial\n";
    assert!(strip_exact_prewarm_imports(init_only, &prewarm).is_none());

    // Extra imports beyond prewarm set fall back cleanly to cold execution.
    let extra = "import Mathlib\nimport Project.Extra\ntheorem demo : True := trivial\n";
    assert!(strip_exact_prewarm_imports(extra, &prewarm).is_none());

    // Comment/lexer tricks on the import line fail closed to cold execution.
    let tricky = "import Mathlib /- comment -/\ntheorem demo : True := trivial\n";
    assert!(strip_exact_prewarm_imports(tricky, &prewarm).is_none());
}

#[test]
fn protocol_roundtrip_and_handshake_gates() {
    let req = VerifyRequest {
        request_id: 7,
        source: "theorem demo : True := trivial\n".into(),
        memory_mb: 8192,
        threads: 1,
        timeout_ms: 30_000,
        output_bytes: 65_536,
        readonly_stdin: true,
    };
    let encoded = encode_verify_request(&req);
    assert!(encoded.ends_with('\n'));
    assert!(encoded.contains("\"request_id\":7"));
    assert!(encoded.contains("\"schema\":1"));

    let pin = BaselinePin {
        expected_lean_version: "4.36.0".into(),
        lean_toolchain: "leanprover/lean4:v4.36.0".into(),
        lake_manifest_sha256: "b".repeat(64),
        project_revision: "c".repeat(40),
        prewarm_imports: vec!["Mathlib".into()],
    };
    let ready_json = format!(
        r#"{{"schema":1,"type":"ready","lean_version":"4.36.0","lean_toolchain":"leanprover/lean4:v4.36.0","lake_manifest_sha256":"{}","project_revision":"{}","prewarm_imports":["Mathlib"],"parent_pid":4242,"parent_threads":1}}"#,
        pin.lake_manifest_sha256, pin.project_revision
    );
    let banner = parse_ready_banner(&ready_json).unwrap();
    validate_ready_banner(&banner, &pin).unwrap();

    // Gate 1: multi-threaded warmup parent MUST be rejected before fork().
    let mut bad_threads = banner.clone();
    bad_threads.parent_threads = 4;
    assert!(validate_ready_banner(&bad_threads, &pin).is_err());

    // Gate 5: version / manifest / revision drift MUST be rejected.
    let mut bad_ver = banner.clone();
    bad_ver.lean_version = "4.35.0".into();
    assert!(validate_ready_banner(&bad_ver, &pin).is_err());

    let resp_json = r#"{"schema":1,"type":"result","request_id":7,"status":"exited","exit_code":0,"signal":null,"diagnostic":"'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n","elapsed_ms":164,"peak_rss_kb":77414,"child_isolated":true}"#;
    let resp = parse_verify_response(resp_json).unwrap();
    assert_eq!(resp.status, ResponseStatus::Exited);
    assert_eq!(resp.peak_rss_kb, Some(77_414));
    assert!(resp.child_isolated);
}

#[test]
fn verify_with_prewarm_enforces_audit_parity_oom_and_template_checks() {
    let fx = WorkspaceFixture::create("parity");
    let spawns = Arc::new(AtomicUsize::new(0));
    let terminated = Arc::new(AtomicUsize::new(0));
    let seen_sources = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(VecDeque::from([
        // 1. Clean passing proof with peak_rss_kb reporting.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 150,
            peak_rss_kb: Some(77_414),
            child_isolated: true,
        }),
        // 2. Lean source error with line remapping across injected frozen bindings.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(1),
            signal: None,
            diagnostic: "<stdin>:7:2: error: type mismatch\n".into(),
            elapsed_ms: 95,
            peak_rss_kb: Some(70_000),
            child_isolated: true,
        }),
        // 3. Forbidden axiom (sorryAx) rejected as LeanDiag.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [sorryAx]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 110,
            peak_rss_kb: Some(72_000),
            child_isolated: true,
        }),
        // 4. Child killed by SIGKILL (OOM) -> ResourceLimit.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: None,
            signal: Some(9),
            diagnostic: String::new(),
            elapsed_ms: 300,
            peak_rss_kb: Some(8_000_000),
            child_isolated: true,
        }),
        // 5. Template elaboration success.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic:
                "\"ProofMeshBenchmarkLeanStarted\" : String\nProofMeshSelfcheckLean:4.36.0\n".into(),
            elapsed_ms: 120,
            peak_rss_kb: Some(75_000),
            child_isolated: true,
        }),
    ])));
    let factory = ScriptedFactory {
        banners: Mutex::new(VecDeque::from([Ok(fx.ready_banner(1001, 1))])),
        replies,
        seen_sources: Arc::clone(&seen_sources),
        spawns: Arc::clone(&spawns),
        terminated: Arc::clone(&terminated),
    };
    let pool = PrewarmPool::with_factory(base_config(false, 100), Box::new(factory)).unwrap();
    let verifier = fx.verifier();
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let source = "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n";
    let module = Module {
        source,
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    // 1. Pass + peak RSS recorded + stripped source sent to supervisor.
    let v1 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(v1.ok && v1.guard_ok && v1.compiler_checked, "{v1:?}");
    assert_eq!(v1.peak_rss_kb, Some(77_414));
    assert_eq!(spawns.load(Ordering::SeqCst), 1);
    let sent = seen_sources.lock().unwrap()[0].clone();
    assert!(
        !sent.contains("import Mathlib"),
        "redundant preloaded import must be stripped: {sent}"
    );
    assert!(sent.contains("#print axioms demo"));
    assert!(sent.contains("ProofMeshSelfcheckLean:"));

    // 2. Source error remaps line 7 -> line 2 (5 injected frozen-binding lines removed).
    let v2 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(!v2.ok && v2.compiler_checked);
    assert_eq!(v2.execution_class, Some(ExecutionClass::LeanDiag));
    assert!(
        v2.diagnostic.contains("<stdin>:2:2: error: type mismatch"),
        "expected remapped line number, got: {}",
        v2.diagnostic
    );

    // 3. Forbidden axiom rejected.
    let v3 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(!v3.ok);
    assert_eq!(v3.execution_class, Some(ExecutionClass::LeanDiag));

    // 4. SIGKILL -> ResourceLimit.
    let v4 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(!v4.ok);
    assert_eq!(v4.execution_class, Some(ExecutionClass::ResourceLimit));

    // 5. Template verification passes.
    let tpl_src = "import Mathlib\ntheorem demo : 1 + 1 = 2 := by sorry\n";
    let tpl_mod = Module {
        source: tpl_src,
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };
    let t5 = verifier.verify_template_with_prewarm(&tpl_mod, &pool, &stop);
    assert!(
        t5.elaborated && t5.guard_ok && t5.compiler_checked,
        "{t5:?}"
    );
    assert_eq!(pool.stats().requests_served, 5);
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    pool.shutdown();
    assert_eq!(terminated.load(Ordering::SeqCst), 1);
}

#[test]
fn supervisor_anomalies_destroy_and_rebuild_parent_and_recycle_at_limit() {
    let fx = WorkspaceFixture::create("recovery");
    let spawns = Arc::new(AtomicUsize::new(0));
    let terminated = Arc::new(AtomicUsize::new(0));
    let replies = Arc::new(Mutex::new(VecDeque::from([
        // Request 1 on parent #2: child_isolated=false -> anomaly -> kill parent #2!
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 50,
            peak_rss_kb: Some(60_000),
            child_isolated: false,
        }),
        // Request 2 on rebuilt parent #3: succeeds (request count = 1 of max 2).
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 50,
            peak_rss_kb: Some(60_000),
            child_isolated: true,
        }),
        // Request 3 on parent #3: succeeds (request count = 2 of max 2).
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 50,
            peak_rss_kb: Some(60_000),
            child_isolated: true,
        }),
        // Request 4 triggers clean recycle -> spawns parent #4 -> succeeds.
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 50,
            peak_rss_kb: Some(60_000),
            child_isolated: true,
        }),
    ])));
    let factory = ScriptedFactory {
        banners: Mutex::new(VecDeque::from([
            // Parent #1 violates Gate 1 (parent_threads = 3) -> immediately rejected & terminated.
            Ok(fx.ready_banner(2001, 3)),
            // Parent #2 passes handshake, then returns child_isolated=false.
            Ok(fx.ready_banner(2002, 1)),
            // Parent #3 serves 2 clean requests (hitting max_requests_per_parent=2).
            Ok(fx.ready_banner(2003, 1)),
            // Parent #4 spawned cleanly on recycle.
            Ok(fx.ready_banner(2004, 1)),
        ])),
        replies,
        seen_sources: Arc::new(Mutex::new(Vec::new())),
        spawns: Arc::clone(&spawns),
        terminated: Arc::clone(&terminated),
    };
    let pool = PrewarmPool::with_factory(base_config(false, 2), Box::new(factory)).unwrap();
    let verifier = fx.verifier();
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    // Call 1: parent #1 rejected due to parent_threads=3 -> EnvFault (fallback_to_cold=false).
    let r1 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert_eq!(r1.execution_class, Some(ExecutionClass::EnvFault));
    assert!(r1.diagnostic.contains("single-threaded"));

    // Call 2: parent #2 returns child_isolated=false -> rejected & destroyed!
    let r2 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert_eq!(r2.execution_class, Some(ExecutionClass::EnvFault));
    assert!(r2.diagnostic.contains("child_isolated"));

    // Calls 3 & 4: parent #3 succeeds twice (pid 2003).
    assert!(verifier.verify_with_prewarm(&module, &pool, &stop).ok);
    assert!(verifier.verify_with_prewarm(&module, &pool, &stop).ok);
    assert_eq!(pool.stats().parent_pid, Some(2003));

    // Call 5: max_requests_per_parent=2 triggers clean recycle to parent #4 (pid 2004).
    assert!(verifier.verify_with_prewarm(&module, &pool, &stop).ok);
    assert_eq!(pool.stats().parent_pid, Some(2004));
    assert_eq!(spawns.load(Ordering::SeqCst), 4);
    assert_eq!(terminated.load(Ordering::SeqCst), 3);
}

#[test]
fn config_validation_rejects_relative_paths_and_invalid_imports() {
    assert!(PrewarmPool::new(PrewarmConfig {
        supervisor_bin: PathBuf::from("relative/pm-lean-prewarm"),
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_secs(10),
        max_requests_per_parent: 100,
        fallback_to_cold: true,
    })
    .is_err());

    assert!(PrewarmPool::new(PrewarmConfig {
        supervisor_bin: abs_supervisor_path(),
        prewarm_imports: vec![],
        startup_timeout: Duration::from_secs(10),
        max_requests_per_parent: 100,
        fallback_to_cold: true,
    })
    .is_err());

    assert!(PrewarmPool::new(PrewarmConfig {
        supervisor_bin: abs_supervisor_path(),
        prewarm_imports: vec!["Mathlib; rm -rf /".into()],
        startup_timeout: Duration::from_secs(10),
        max_requests_per_parent: 100,
        fallback_to_cold: true,
    })
    .is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_process_supervisor_enforces_hardening_env_and_ipc_roundtrip() {
    use std::os::unix::fs::PermissionsExt;

    let fx = WorkspaceFixture::create("linux-proc");
    let sup_script = fx.dir.join("mock-prewarm-supervisor.sh");
    let script = format!(
        r#"#!/bin/sh
set -eu
if [ "${{LEAN_NUM_THREADS:-}}" != "0" ]; then
  echo "BAD_LEAN_NUM_THREADS" >&2
  exit 91
fi
if [ -r /proc/self/status ]; then
  nnp=""
  while IFS= read -r l; do
    case "$l" in NoNewPrivs:*) nnp="$l" ;; esac
  done < /proc/self/status
  case "$nnp" in *1) ;; *) exit 92 ;; esac
fi
if [ "$(ulimit -c)" != "0" ]; then
  exit 93
fi
printf '{{"schema":1,"type":"ready","lean_version":"4.36.0","lean_toolchain":"leanprover/lean4:v4.36.0","lake_manifest_sha256":"{}","project_revision":"{}","prewarm_imports":["Mathlib"],"parent_pid":%s,"parent_threads":1}}\n' "$$"
while IFS= read -r line; do
  rest="${{line#*\"request_id\":}}"
  req_id="${{rest%%[!0-9]*}}"
  printf '{{"schema":1,"type":"result","request_id":%s,"status":"exited","exit_code":0,"signal":null,"diagnostic":"'\''demo'\'' depends on axioms: [propext]\\nProofMeshSelfcheckLean:4.36.0\\n","elapsed_ms":12,"peak_rss_kb":77000,"child_isolated":true}}\n' "$req_id"
done
"#,
        fx.manifest_sha, fx.revision
    );
    fs::write(&sup_script, script).unwrap();
    let mut perms = fs::metadata(&sup_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&sup_script, perms).unwrap();

    let pool = PrewarmPool::new(PrewarmConfig {
        supervisor_bin: sup_script,
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_secs(10),
        max_requests_per_parent: 10,
        fallback_to_cold: false,
    })
    .unwrap();
    let verifier = fx.verifier();
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    let v = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(v.ok && v.guard_ok && v.compiler_checked, "{v:?}");
    assert_eq!(v.peak_rss_kb, Some(77_000));
    assert_eq!(pool.stats().requests_served, 1);
    pool.shutdown();
}

#[test]
fn bubblewrap_policy_bypasses_prewarm_and_never_spawns_supervisor() {
    let fx = WorkspaceFixture::create("bwrap-bypass");
    let spawns = Arc::new(AtomicUsize::new(0));
    let factory = ScriptedFactory {
        banners: Mutex::new(VecDeque::from([Ok(fx.ready_banner(3001, 1))])),
        replies: Arc::new(Mutex::new(VecDeque::new())),
        seen_sources: Arc::new(Mutex::new(Vec::new())),
        spawns: Arc::clone(&spawns),
        terminated: Arc::new(AtomicUsize::new(0)),
    };
    let pool = PrewarmPool::with_factory(base_config(false, 100), Box::new(factory)).unwrap();
    let mut verifier = fx.verifier();
    verifier.sandbox = SandboxPolicy::Bubblewrap {
        bwrap_bin: abs_supervisor_path(),
        readonly_stdin: true,
    };
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    // Bubblewrap must NEVER spawn or enter the unsandboxed prewarm supervisor;
    // it routes directly to cold execution (which fails here since fake-lean
    // does not exist, proving the cold path ran instead of prewarm).
    let verdict = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(!verdict.ok);
    assert_eq!(
        spawns.load(Ordering::SeqCst),
        0,
        "Bubblewrap policy must not spawn prewarm supervisor"
    );
    assert_eq!(pool.stats().cold_fallbacks, 1);
}

#[test]
fn protocol_timed_out_and_cancelled_responses_recycle_parent() {
    let fx = WorkspaceFixture::create("proto-recycle");
    let spawns = Arc::new(AtomicUsize::new(0));
    let terminated = Arc::new(AtomicUsize::new(0));
    let replies = Arc::new(Mutex::new(VecDeque::from([
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::TimedOut,
            exit_code: None,
            signal: Some(9),
            diagnostic: String::new(),
            elapsed_ms: 1000,
            peak_rss_kb: None,
            child_isolated: true,
        }),
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Cancelled,
            exit_code: None,
            signal: None,
            diagnostic: String::new(),
            elapsed_ms: 50,
            peak_rss_kb: None,
            child_isolated: true,
        }),
        Ok(VerifyResponse {
            request_id: 0,
            status: ResponseStatus::Exited,
            exit_code: Some(0),
            signal: None,
            diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                .into(),
            elapsed_ms: 40,
            peak_rss_kb: Some(71_000),
            child_isolated: true,
        }),
    ])));
    let factory = ScriptedFactory {
        banners: Mutex::new(VecDeque::from([
            Ok(fx.ready_banner(4001, 1)),
            Ok(fx.ready_banner(4002, 1)),
            Ok(fx.ready_banner(4003, 1)),
        ])),
        replies,
        seen_sources: Arc::new(Mutex::new(Vec::new())),
        spawns: Arc::clone(&spawns),
        terminated: Arc::clone(&terminated),
    };
    let pool = PrewarmPool::with_factory(base_config(false, 100), Box::new(factory)).unwrap();
    let verifier = fx.verifier();
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    let r1 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert_eq!(r1.execution_class, Some(ExecutionClass::ResourceLimit));
    assert_eq!(terminated.load(Ordering::SeqCst), 1);
    assert_eq!(pool.stats().parent_pid, None);

    let r2 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert_eq!(r2.execution_class, Some(ExecutionClass::Transport));
    assert_eq!(terminated.load(Ordering::SeqCst), 2);
    assert_eq!(pool.stats().parent_pid, None);

    let r3 = verifier.verify_with_prewarm(&module, &pool, &stop);
    assert!(r3.ok, "{r3:?}");
    assert_eq!(spawns.load(Ordering::SeqCst), 3);
    assert_eq!(pool.stats().parent_restarts, 2);
    assert_eq!(pool.stats().parent_pid, Some(4003));
    pool.shutdown();
}

#[test]
fn queued_caller_respects_deadline_and_cancellation_while_pool_is_busy() {
    struct BlockingSession {
        banner: ReadyBanner,
        started: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }
    impl PrewarmSession for BlockingSession {
        fn ready_banner(&self) -> &ReadyBanner {
            &self.banner
        }
        fn execute(
            &mut self,
            req: &VerifyRequest,
            deadline: Instant,
            cancelled: &AtomicBool,
        ) -> Result<VerifyResponse, SessionError> {
            self.started.store(true, Ordering::Release);
            while !self.release.load(Ordering::Acquire) {
                if cancelled.load(Ordering::Acquire) {
                    return Err(SessionError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(SessionError::TimedOut);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(VerifyResponse {
                request_id: req.request_id,
                status: ResponseStatus::Exited,
                exit_code: Some(0),
                signal: None,
                diagnostic: "'demo' depends on axioms: [propext]\nProofMeshSelfcheckLean:4.36.0\n"
                    .into(),
                elapsed_ms: 50,
                peak_rss_kb: Some(70_000),
                child_isolated: true,
            })
        }
        fn terminate(&mut self) {}
    }
    struct BlockingFactory {
        banner: ReadyBanner,
        started: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
    }
    impl SessionFactory for BlockingFactory {
        fn spawn(
            &self,
            _spec: &SpawnSpec<'_>,
            _cancelled: &AtomicBool,
        ) -> Result<Box<dyn PrewarmSession>, SessionError> {
            Ok(Box::new(BlockingSession {
                banner: self.banner.clone(),
                started: Arc::clone(&self.started),
                release: Arc::clone(&self.release),
            }))
        }
    }

    let fx = Arc::new(WorkspaceFixture::create("queue-bounds"));
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let pool = PrewarmPool::with_factory(
        base_config(false, 100),
        Box::new(BlockingFactory {
            banner: fx.ready_banner(5001, 1),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }),
    )
    .unwrap();

    let fx1 = Arc::clone(&fx);
    let pool1 = pool.clone();
    let t1 = std::thread::spawn(move || {
        let v = fx1.verifier();
        let allowed = BTreeSet::from(["Mathlib".to_owned()]);
        let stop = AtomicBool::new(false);
        let module = Module {
            source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
            signatures: &["theorem demo : 1 + 1 = 2"],
            allowed_imports: &allowed,
            target_module: None,
        };
        v.verify_with_prewarm(&module, &pool1, &stop)
    });

    while !started.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(5));
    }

    // Queued caller #2 with short deadline returns ResourceLimit promptly while #1 holds the slot.
    let mut v2 = fx.verifier();
    v2.limits.timeout = Duration::from_millis(80);
    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop2 = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };
    let t_start = Instant::now();
    let res2 = v2.verify_with_prewarm(&module, &pool, &stop2);
    assert_eq!(res2.execution_class, Some(ExecutionClass::ResourceLimit));
    assert!(
        t_start.elapsed() < Duration::from_secs(2),
        "queued timeout took too long: {:?}",
        t_start.elapsed()
    );

    // Queued caller #3 cancelled mid-wait returns Transport promptly.
    let stop3 = Arc::new(AtomicBool::new(false));
    let stop3_flip = Arc::clone(&stop3);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        stop3_flip.store(true, Ordering::Release);
    });
    let res3 = fx.verifier().verify_with_prewarm(&module, &pool, &stop3);
    assert_eq!(res3.execution_class, Some(ExecutionClass::Transport));

    // Release caller #1 -> completes cleanly.
    release.store(true, Ordering::Release);
    assert!(t1.join().unwrap().ok);
    pool.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_hung_supervisor_blocking_write_respects_deadline_and_cleans_up() {
    use std::os::unix::fs::PermissionsExt;

    let fx = WorkspaceFixture::create("linux-hung-write");
    let sup_script = fx.dir.join("hung-write-supervisor.sh");
    // Emits valid `ready`, then sleeps without ever reading stdin so a >128 KiB
    // request overflows the 64 KiB Linux pipe buffer and would block forever
    // unless `stdin` is non-blocking and bounded by `deadline`.
    let script = format!(
        r#"#!/bin/sh
set -eu
printf '{{"schema":1,"type":"ready","lean_version":"4.36.0","lean_toolchain":"leanprover/lean4:v4.36.0","lake_manifest_sha256":"{}","project_revision":"{}","prewarm_imports":["Mathlib"],"parent_pid":%s,"parent_threads":1}}\n' "$$"
if [ -x /bin/sleep ]; then exec /bin/sleep 30; else exec /usr/bin/sleep 30; fi
"#,
        fx.manifest_sha, fx.revision
    );
    fs::write(&sup_script, script).unwrap();
    let mut perms = fs::metadata(&sup_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&sup_script, perms).unwrap();

    let pool = PrewarmPool::new(PrewarmConfig {
        supervisor_bin: sup_script,
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_secs(5),
        max_requests_per_parent: 10,
        fallback_to_cold: false,
    })
    .unwrap();
    let mut verifier = fx.verifier();
    verifier.limits.timeout = Duration::from_millis(300);

    // >200 KiB valid Lean source (exceeds 64 KiB Linux pipe capacity).
    let mut big_src = String::from("import Mathlib\n");
    for _ in 0..2500 {
        big_src.push_str(
            "-- padding line to overflow linux stdin pipe buffer without touching proof body\n",
        );
    }
    big_src.push_str("theorem demo : 1 + 1 = 2 := by decide\n");

    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: &big_src,
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    let started = Instant::now();
    let verdict = verifier.verify_with_prewarm(&module, &pool, &stop);
    let elapsed = started.elapsed();
    assert_eq!(
        verdict.execution_class,
        Some(ExecutionClass::ResourceLimit),
        "expected ResourceLimit on hung stdin write, got: {verdict:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "blocking write ignored deadline (elapsed {elapsed:?})"
    );
    assert_eq!(pool.stats().parent_restarts, 1);
    assert_eq!(pool.stats().parent_pid, None);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_startup_timeout_falls_back_to_cold_with_remaining_budget() {
    use std::os::unix::fs::PermissionsExt;

    let fx = WorkspaceFixture::create("linux-startup-fallback");
    let sup_script = fx.dir.join("slow-startup-supervisor.sh");
    fs::write(
        &sup_script,
        "#!/bin/sh\nif [ -x /bin/sleep ]; then exec /bin/sleep 30; else exec /usr/bin/sleep 30; fi\n",
    )
    .unwrap();
    let mut sp = fs::metadata(&sup_script).unwrap().permissions();
    sp.set_mode(0o755);
    fs::set_permissions(&sup_script, sp).unwrap();

    // Fast fake cold `lean --stdin` that passes immediately.
    fs::write(
        &fx.lean_bin,
        "#!/bin/sh\nprintf \"'demo' depends on axioms: [propext]\\nProofMeshSelfcheckLean:4.36.0\\n\"\n",
    )
    .unwrap();
    let mut lp = fs::metadata(&fx.lean_bin).unwrap().permissions();
    lp.set_mode(0o755);
    fs::set_permissions(&fx.lean_bin, lp).unwrap();

    let allowed = BTreeSet::from(["Mathlib".to_owned()]);
    let stop = AtomicBool::new(false);
    let module = Module {
        source: "import Mathlib\ntheorem demo : 1 + 1 = 2 := by decide\n",
        signatures: &["theorem demo : 1 + 1 = 2"],
        allowed_imports: &allowed,
        target_module: None,
    };

    // Case A: startup_timeout (150ms) < job timeout (5s) -> falls back cleanly to cold lean.
    let pool_a = PrewarmPool::new(PrewarmConfig {
        supervisor_bin: sup_script.clone(),
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_millis(150),
        max_requests_per_parent: 10,
        fallback_to_cold: true,
    })
    .unwrap();
    let mut v_a = fx.verifier();
    v_a.limits.timeout = Duration::from_secs(5);
    let out_a = v_a.verify_with_prewarm(&module, &pool_a, &stop);
    assert!(
        out_a.ok && out_a.compiler_checked,
        "expected cold fallback success: {out_a:?}"
    );
    assert_eq!(pool_a.stats().cold_fallbacks, 1);

    // Case B: job timeout (150ms) < startup_timeout (5s) -> overall deadline expires
    // as ResourceLimit without running a second full timeout in cold fallback.
    let pool_b = PrewarmPool::new(PrewarmConfig {
        supervisor_bin: sup_script,
        prewarm_imports: vec!["Mathlib".into()],
        startup_timeout: Duration::from_secs(5),
        max_requests_per_parent: 10,
        fallback_to_cold: true,
    })
    .unwrap();
    let mut v_b = fx.verifier();
    v_b.limits.timeout = Duration::from_millis(150);
    let started = Instant::now();
    let out_b = v_b.verify_with_prewarm(&module, &pool_b, &stop);
    assert_eq!(
        out_b.execution_class,
        Some(ExecutionClass::ResourceLimit),
        "expected ResourceLimit when job deadline expires during startup: {out_b:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "startup timeout exceeded job deadline: {:?}",
        started.elapsed()
    );
}
