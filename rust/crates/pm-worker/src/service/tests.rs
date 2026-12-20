use super::{
    plan::{parse_runner_result, validate_lean_plan, validate_runner_plan, Plan, RunnerPlan},
    tick, Options, ServiceConfig, TickOutcome, STOP,
};
use pm_verifier_contract::protocol::{ExecutionLease, FailureClass, Outcome, Receipt, Request};
use reqwest::blocking::Client;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
    sync::atomic::Ordering,
    thread,
    time::Duration,
};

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

fn test_cfg(
    plans: PathBuf,
    capability: Option<&str>,
    environment: Option<&str>,
    allowlist: Option<BTreeSet<PathBuf>>,
) -> ServiceConfig {
    ServiceConfig {
        base: reqwest::Url::parse("http://127.0.0.1:8791/").unwrap(),
        token: "worker-token-0123456789abcdef01234567".into(),
        worker_id: "worker-1".into(),
        capability: capability.map(ToOwned::to_owned),
        environment: environment.map(ToOwned::to_owned),
        plans,
        poll_interval: Duration::from_millis(100),
        renew_interval: None,
        runner_allowlist: allowlist,
    }
}

#[test]
fn options_parse_accepts_service_flags_and_rejects_secrets_or_duplicates() {
    let opts = Options::parse(
        [
            "--url",
            "http://127.0.0.1:8791",
            "--worker-id",
            "w-1",
            "--capability",
            "lean4:l1",
            "--environment",
            "lean436",
            "--poll-ms",
            "250",
            "--renew-secs",
            "10",
        ]
        .into_iter()
        .map(ToOwned::to_owned),
    )
    .unwrap();
    assert_eq!(opts.worker_id.as_deref(), Some("w-1"));
    assert_eq!(opts.capability.as_deref(), Some("lean4:l1"));
    assert_eq!(opts.environment.as_deref(), Some("lean436"));
    assert_eq!(opts.poll_ms, Some(250));
    assert_eq!(opts.renew_secs, Some(10));

    let bad_token = Options::parse(["--token", "secret"].into_iter().map(ToOwned::to_owned));
    assert!(bad_token.is_err());
    let dup = Options::parse(
        ["--poll-ms", "100", "--poll-ms", "200"]
            .into_iter()
            .map(ToOwned::to_owned),
    );
    assert!(dup.is_err());
}

#[test]
fn runner_plan_rejects_lean4_traversal_symlink_writable_and_allowlist_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.json");
    fs::write(&input, b"{\"ok\":true}").unwrap();
    let prog = dir.path().join("runner.sh");
    fs::write(&prog, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o755)).unwrap();

    let good_req = sample_req("lab725:holdout-check", b"{\"ok\":true}");
    let lean_req = sample_req("lean4:l1", b"{\"ok\":true}");
    let bad_digest_req = sample_req("lab725:holdout-check", b"other");
    let cfg = test_cfg(dir.path().to_path_buf(), None, None, None);

    let plan = RunnerPlan {
        request: good_req.clone(),
        program: prog.clone(),
        args: vec![],
        input_file: input.clone(),
        timeout_secs: 10,
        max_output_bytes: 4096,
    };
    assert!(!validate_runner_plan(&plan, &lean_req, &cfg));
    assert!(!validate_runner_plan(&plan, &bad_digest_req, &cfg));
    assert!(validate_runner_plan(&plan, &good_req, &cfg));

    // Reject path traversal in program or input_file.
    let mut traversal = RunnerPlan {
        request: good_req.clone(),
        program: dir.path().join("sub/../runner.sh"),
        args: vec![],
        input_file: input.clone(),
        timeout_secs: 10,
        max_output_bytes: 4096,
    };
    assert!(!validate_runner_plan(&traversal, &good_req, &cfg));
    traversal.program = prog.clone();
    traversal.input_file = dir.path().join("sub/../input.json");
    assert!(!validate_runner_plan(&traversal, &good_req, &cfg));

    // Reject symlink input_file.
    let link = dir.path().join("input-link.json");
    symlink(&input, &link).unwrap();
    let sym_plan = RunnerPlan {
        request: good_req.clone(),
        program: prog.clone(),
        args: vec![],
        input_file: link,
        timeout_secs: 10,
        max_output_bytes: 4096,
    };
    assert!(!validate_runner_plan(&sym_plan, &good_req, &cfg));

    // Reject world-writable or non-executable program.
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(!validate_runner_plan(&plan, &good_req, &cfg));
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!validate_runner_plan(&plan, &good_req, &cfg));
    fs::set_permissions(&prog, fs::Permissions::from_mode(0o755)).unwrap();

    // Enforce configured capability/environment and runner allowlist.
    let cap_cfg = test_cfg(dir.path().to_path_buf(), Some("other:cap"), None, None);
    assert!(!validate_runner_plan(&plan, &good_req, &cap_cfg));

    let other_bin = dir.path().join("other.sh");
    fs::write(&other_bin, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut deny_list = BTreeSet::new();
    deny_list.insert(fs::canonicalize(&other_bin).unwrap());
    let deny_cfg = test_cfg(dir.path().to_path_buf(), None, None, Some(deny_list));
    assert!(!validate_runner_plan(&plan, &good_req, &deny_cfg));

    let mut allow_list = BTreeSet::new();
    allow_list.insert(fs::canonicalize(&prog).unwrap());
    let allow_cfg = test_cfg(dir.path().to_path_buf(), None, None, Some(allow_list));
    assert!(validate_runner_plan(&plan, &good_req, &allow_cfg));
}

#[test]
fn lean_plan_deserializes_allowed_imports_and_enforces_scope() {
    let dir = tempfile::tempdir().unwrap();
    let src = "theorem goal : True := by trivial\n";
    let req = Request {
        capability: "lean4:l1-glue".into(),
        environment_id: "lean436".into(),
        content_sha256: hex::encode(Sha256::digest(src.as_bytes())),
        ..sample_req("lean4:l1-glue", src.as_bytes())
    };
    let doc = json!({
        "request": req,
        "source": src,
        "signatures": ["theorem goal : True"],
        "allowed_imports": ["Mathlib.Data.Nat.Basic", "Init"],
        "lean": dir.path().join("lean"),
        "directory": dir.path(),
        "revision": "a".repeat(40),
        "toolchain": "leanprover/lean4:v4.36.0",
        "manifest_sha256": "b".repeat(64)
    });
    let Plan::Lean(plan) = serde_json::from_value::<Plan>(doc).unwrap() else {
        panic!("expected LeanPlan");
    };
    assert!(plan.allowed_imports.contains("Mathlib.Data.Nat.Basic"));
    assert!(plan.allowed_imports.contains("Init"));
    let cfg = test_cfg(
        dir.path().to_path_buf(),
        Some("lean4:l1-glue"),
        Some("lean436"),
        None,
    );
    assert!(validate_lean_plan(&plan, &req, &cfg));

    // Never infer L2 verdicts from L1 strict checker.
    let l2_req = Request {
        capability: "lean4:l2".into(),
        ..req
    };
    let l2_cfg = test_cfg(
        dir.path().to_path_buf(),
        Some("lean4:l2"),
        Some("lean436"),
        None,
    );
    assert!(!validate_lean_plan(&plan, &l2_req, &l2_cfg));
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
        json!({
            "schema_version": 2,
            "request_id": req.request_id,
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "passed"
        }),
        json!({
            "schema_version": 1,
            "request_id": "other",
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "passed"
        }),
        json!({
            "schema_version": 1,
            "request_id": req.request_id,
            "config_sha256": "BAD",
            "result_sha256": digest,
            "outcome": "passed"
        }),
        json!({
            "schema_version": 1,
            "request_id": req.request_id,
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "not_run"
        }),
        json!({
            "schema_version": 1,
            "request_id": req.request_id,
            "config_sha256": digest,
            "result_sha256": digest,
            "outcome": "passed",
            "extra": 1
        }),
    ] {
        assert_eq!(
            parse_runner_result(bad.to_string().as_bytes(), &req),
            (Outcome::InfraFault, Some(FailureClass::Environment))
        );
    }
}

#[test]
fn lease_renewer_renews_during_slow_runner_job() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.json");
    fs::write(&input, b"{\"sample\":1}").unwrap();
    let req = sample_req("lab725:holdout-check", b"{\"sample\":1}");
    let digest = "c".repeat(64);
    let script = dir.path().join("slow-runner.sh");
    let body = json!({
        "schema_version": 1,
        "request_id": req.request_id,
        "config_sha256": digest,
        "result_sha256": digest,
        "outcome": "passed"
    })
    .to_string();
    fs::write(
        &script,
        format!("#!/bin/sh\nsleep 2\nprintf '%s\\n' '{body}'\n"),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let plan_json = json!({
        "request": req,
        "program": script,
        "args": [],
        "input_file": input,
        "timeout_secs": 15,
        "max_output_bytes": 4096
    });
    let plan_file = dir.path().join(format!(
        "{}.json",
        hex::encode(Sha256::digest(req.request_id.as_bytes()))
    ));
    fs::write(&plan_file, plan_json.to_string()).unwrap();

    let lease = ExecutionLease {
        lease_id: "lease-0000000000000001".into(),
        request_id: req.request_id.clone(),
        worker_id: "worker-1".into(),
        epoch: 1,
        attempt: 1,
        acquired_at: 100,
        expires_at: 220,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let req_clone = req.clone();
    let lease_clone = lease.clone();
    let server = thread::spawn(move || {
        let mut renew_count = 0usize;
        let mut completed_outcome = None;
        for _ in 0..10 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut len = 0usize;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((_, v)) = line
                    .split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut body).unwrap();
            }
            let mut stream = reader.into_inner();
            let reply = match path.as_str() {
                "/v1/claim" => json!({ "request": req_clone, "lease": lease_clone }),
                "/v1/renew" => {
                    renew_count += 1;
                    let mut renewed = lease_clone.clone();
                    renewed.expires_at += 60 * renew_count as u64;
                    json!(renewed)
                }
                "/v1/complete" => {
                    let receipt: Receipt = serde_json::from_slice(&body).unwrap();
                    completed_outcome = Some(receipt.outcome);
                    json!({ "status": "completed", "receipt": receipt })
                }
                other => panic!("unexpected endpoint {other}"),
            };
            let text = reply.to_string();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                text.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(text.as_bytes()).unwrap();
            if completed_outcome.is_some() {
                break;
            }
        }
        (renew_count, completed_outcome)
    });

    let mut cfg = test_cfg(
        dir.path().to_path_buf(),
        Some("lab725:holdout-check"),
        Some("runner-v1"),
        None,
    );
    cfg.base = reqwest::Url::parse(&format!("http://{addr}/")).unwrap();
    cfg.renew_interval = Some(Duration::from_secs(1));
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    STOP.store(false, Ordering::Release);
    let outcome = tick(&client, &cfg).unwrap();
    assert_eq!(outcome, TickOutcome::Processed);
    let (renew_count, completed_outcome) = server.join().unwrap();
    assert!(renew_count >= 1, "expected at least one /v1/renew call");
    assert_eq!(completed_outcome, Some(Outcome::Passed));
}
