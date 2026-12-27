# Prewarmed Read-Only Mathlib Executor (`#57` Plan C Prototype)

This document specifies the opt-in prewarm executor backend implemented in
`pm-executor::prewarm` (PR 1 of `ProofMesh-Verifier#57` Plan C) and the
contract required for the companion single-threaded Lean 4.36.0 `fork()`
supervisor binary (`pm-lean-prewarm`, PR 2).

## Motivation

On Lean 4.36.0 with full Mathlib (8,731 `.olean` files), cold `lean --stdin`
spends ~8.6s P50 and ~6.86 GiB RSS per process deserializing `.olean` regions
(`ProofMesh-Verifier#57` Spike report). A dedicated single-threaded warmup
parent that loads the immutable baseline once and `fork()`s a one-shot
isolated child per verification reduces full-Mathlib latency to ~164 ms P50
and ~75.6 MiB PSS per concurrent slot via Linux Copy-on-Write (COW).

## Architecture & Safety Invariants

1. **Opt-in only**: `Verifier::verify` and `Verifier::verify_template` remain
   unchanged cold `lean --stdin` paths. Callers opt in via
   `Verifier::verify_with_prewarm` / `Verifier::verify_template_with_prewarm`
   with an explicit `PrewarmPool`.
2. **Import soundness**: `strip_exact_prewarm_imports` only admits a module
   when its header import set matches `PrewarmConfig::prewarm_imports`
   exactly and every import line is a clean, uncommented single-line
   `import <mod>`. Non-matching files (e.g., `import Init` only, or extra
   project modules) fall back to cold execution so preloaded libraries are
   never silently exposed. Stripped lines become blank lines so `<stdin>:L:C`
   line numbers stay identical.
3. **Single-threaded warmup parent (Gate 1)**: `LinuxProcessSession::spawn`
   launches `supervisor_bin` in its own process group with `env_clear()`,
   `LEAN_NUM_THREADS=0`, `PR_SET_PDEATHSIG(SIGKILL)`, `PR_SET_NO_NEW_PRIVS=1`,
   `PR_SET_DUMPABLE=0`, and `RLIMIT_CORE=0`. Handshake validation fails closed
   unless `parent_threads == 1` and all baseline pins (`lean_version`,
   `lean_toolchain`, `lake_manifest_sha256`, `project_revision`,
   `prewarm_imports`) match.
4. **Sandbox policy parity & per-job child isolation (Gate 2)**: Until PR 2
   implements verifiable `Bubblewrap`/namespace isolation inside the
   supervisor, only `SandboxPolicy::Direct` routes through prewarm; callers
   requesting `SandboxPolicy::Bubblewrap` stay on the full cold `bwrap` path
   so isolation is never downgraded. Every supervisor result must attest
   `child_isolated: true` (isolated `0700` work dir, `umask(077)`,
   `PR_SET_DUMPABLE=0`, `PR_SET_NO_NEW_PRIVS`, `RLIMIT_CORE=0`,
   `RLIMIT_FSIZE=0` when `readonly_stdin`, process-group reap). Missing
   attestation, `request_id` mismatch, or `internal_error` immediately kills
   the supervisor process group and falls back (or fails closed as `EnvFault`
   when `fallback_to_cold == false`).
5. **End-to-end deadline & cancellation enforcement**: A single job deadline
   bounds slot queueing (`Condvar::wait_timeout`), non-blocking `stdin` writes
   (`O_NONBLOCK`), non-blocking `stdout` reads, and any cold fallback (elapsed
   prewarm time is deducted from `limits.timeout` before falling back to
   `probe::execute_targets`).
6. **Verdict & audit parity (Gate 4)**: Prewarm execution reuses the exact
   `probe.rs` frozen-binding insertion, line remapping,
   `ProofMeshSelfcheckLean:<version>` marker verification, `sorry` detection,
   `#print axioms` suffix audit, and OOM/signal `resource_failure_code`
   classification.
7. **Self-healing & recycling (Gate 5)**: Baseline drift, crashes,
   transport-level or protocol-level `timed_out` / `cancelled` outcomes, or
   reaching `max_requests_per_parent` terminate and rebuild a fresh supervisor
   process group.

## NDJSON IPC Protocol (`schema: 1`)

### Supervisor -> Executor (`ReadyBanner`, emitted once after warmup)

```json
{"schema":1,"type":"ready","lean_version":"4.36.0","lean_toolchain":"leanprover/lean4:v4.36.0","lake_manifest_sha256":"<64-hex>","project_revision":"<40-hex>","prewarm_imports":["Mathlib"],"parent_pid":12345,"parent_threads":1}
```

### Executor -> Supervisor (`VerifyRequest`, one JSON line per job)

```json
{"schema":1,"type":"verify","request_id":1,"source":"...","memory_mb":8192,"threads":1,"timeout_ms":90000,"output_bytes":65536,"readonly_stdin":true}
```

### Supervisor -> Executor (`VerifyResponse`, one JSON line per job)

```json
{"schema":1,"type":"result","request_id":1,"status":"exited","exit_code":0,"signal":null,"diagnostic":"...","elapsed_ms":164,"peak_rss_kb":77414,"child_isolated":true}
```

Allowed `status` values: `"exited"`, `"timed_out"`, `"output_limit"`,
`"cancelled"`, `"internal_error"`.

## Next Phase (PR 2)

1. Implement the standalone single-threaded `pm-lean-prewarm` binary against
   Lean 4.36.0 (`enableInitializersExecution` -> `importModules(loadExts := true)`
   -> `lean_init_task_manager_using(1)` -> zero parent tasks -> `fork()` per
   request) speaking `schema: 1`.
2. Wire an opt-in `pm-worker` feature flag (e.g., `PM_VERIFY_PREWARM_BIN`)
   plus per-request Unix-socket multiplexing if N-way concurrent `fork()`
   children are needed per worker process.
3. Run the 6 real-image regression gates inside the pinned Mathlib Docker
   image (50-burst, 4x concurrent COW PSS, poisoning, OOM, `SIGSEGV`,
   timeout/cancellation).
