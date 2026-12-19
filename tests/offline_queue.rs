use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use pm_verifier_contract::queue::{QueueConfig, VerifierQueue};
use pm_verifier_contract::{
    preview, Claim, CompleteOutcome, EnqueueOutcome, FailureClass, JobState, Outcome, Receipt,
    Request, SCHEMA_VERSION,
};
use serde_json::{json, Value};

const DIGEST: &str = "5d662fe352e21e04c5597d608de7350a8ebfa1df9f52a397cc70d04c8daa10d6";

fn request(id: &str) -> Request {
    Request {
        schema_version: SCHEMA_VERSION,
        request_id: id.into(),
        project_id: "demo".into(),
        bench_id: "lean4-proof".into(),
        manifest_version: "0.1.0".into(),
        work_id: "work-lean4-proof".into(),
        work_version: 1,
        delivery_id: "delivery-lean4-proof".into(),
        capability: "lean4:l1".into(),
        environment_id: "fixture-v1".into(),
        content_sha256: DIGEST.into(),
    }
}

fn claim(queue: &mut VerifierQueue, worker: &str, now: i64) -> Claim {
    queue
        .claim(worker, now)
        .expect("claim")
        .expect("a queued job")
}

fn receipt(
    claim: &Claim,
    outcome: Outcome,
    failure_class: Option<FailureClass>,
    trusted: bool,
) -> Receipt {
    let req = &claim.request;
    Receipt {
        schema_version: SCHEMA_VERSION,
        request_id: req.request_id.clone(),
        project_id: req.project_id.clone(),
        bench_id: req.bench_id.clone(),
        manifest_version: req.manifest_version.clone(),
        work_id: req.work_id.clone(),
        work_version: req.work_version,
        delivery_id: req.delivery_id.clone(),
        capability: req.capability.clone(),
        environment_id: req.environment_id.clone(),
        content_sha256: req.content_sha256.clone(),
        lease_id: claim.lease.lease_id.clone(),
        lease_epoch: claim.lease.epoch,
        issued_by: claim.lease.worker_id.clone(),
        outcome,
        failure_class,
        trusted,
    }
}

fn config(ttl: i64, trusted: Option<&str>) -> QueueConfig {
    QueueConfig {
        lease_ttl: ttl,
        trusted_executor: trusted.map(str::to_string),
    }
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "pm_verifier_queue_{tag}_{}_{nanos}",
        std::process::id()
    ))
}

#[test]
fn request_validation_and_offline_preview_never_issue_verdict() {
    let input = serde_json::to_vec(&request("demo-request")).unwrap();
    let previewed = preview(&input).unwrap();
    assert_eq!(previewed["execution"], "not_run");
    assert_eq!(previewed["verdict"], Value::Null);
    assert_eq!(
        previewed["request"],
        serde_json::to_value(request("demo-request")).unwrap()
    );

    for (field, bad) in [
        ("schema_version", json!(2)),
        ("work_version", json!(0)),
        ("request_id", json!("")),
        ("request_id", json!("bad/id")),
        ("content_sha256", json!("A".repeat(64))),
        ("environment_id", json!(null)),
        ("verdict", json!("pass")),
    ] {
        let mut req: Value = serde_json::from_slice(&input).unwrap();
        req[field] = bad;
        assert!(
            preview(&serde_json::to_vec(&req).unwrap()).is_none(),
            "{field}"
        );
    }
    assert_eq!(preview(b"{}"), None);
}

#[test]
fn enqueue_is_idempotent_and_rejects_same_key_different_content() {
    let mut queue = VerifierQueue::in_memory(QueueConfig::default());
    assert_eq!(
        queue.enqueue(request("r1"), 100).unwrap(),
        EnqueueOutcome::Enqueued {
            request_id: "r1".into()
        }
    );
    assert_eq!(
        queue.enqueue(request("r1"), 101).unwrap(),
        EnqueueOutcome::Duplicate {
            request_id: "r1".into()
        }
    );
    let mut changed = request("r1");
    changed.work_version = 2;
    assert!(matches!(
        queue.enqueue(changed, 102).unwrap_err(),
        pm_verifier_contract::QueueError::RequestConflict { request_id } if request_id == "r1"
    ));
    assert_eq!(queue.pending_count(), 1);
    assert!(matches!(
        queue.enqueue(request("r2"), 103).unwrap(),
        EnqueueOutcome::Enqueued { .. }
    ));
}

#[test]
fn concurrent_claims_hand_out_a_job_once() {
    let queue = Arc::new(Mutex::new(VerifierQueue::in_memory(QueueConfig::default())));
    queue.lock().unwrap().enqueue(request("r1"), 100).unwrap();
    let mut handles = Vec::new();
    for index in 0..8 {
        let queue = Arc::clone(&queue);
        handles.push(std::thread::spawn(move || {
            queue
                .lock()
                .unwrap()
                .claim(&format!("worker-{index}"), 100)
                .unwrap()
        }));
    }
    let mut claims = 0;
    for handle in handles {
        if handle.join().unwrap().is_some() {
            claims += 1;
        }
    }
    assert_eq!(claims, 1, "one queued job must be leased exactly once");
    let queue = queue.lock().unwrap();
    assert_eq!(queue.query("r1").unwrap().state, JobState::Leased);
}

#[test]
fn lease_expiry_requeues_with_new_epoch_and_stale_lease_is_rejected() {
    let mut queue = VerifierQueue::in_memory(config(30, None));
    queue.enqueue(request("r1"), 100).unwrap();
    let first = claim(&mut queue, "worker-a", 100);
    assert_eq!(first.lease.epoch, 1);
    assert_eq!(first.lease.expires_at, 130);

    // Renewal extends the live lease.
    let renewed = queue
        .renew("worker-a", &first.lease.lease_id, 1, 120)
        .unwrap();
    assert_eq!(renewed.expires_at, 150);
    assert!(matches!(
        queue
            .renew("worker-b", &first.lease.lease_id, 1, 121)
            .unwrap_err(),
        pm_verifier_contract::QueueError::StaleLease { .. }
    ));

    // Timeout re-queue: the expired lease is dropped and a new claim gets a
    // new epoch while the old epoch stays stale.
    assert_eq!(queue.reap(151), vec!["r1".to_string()]);
    let stale = receipt(&first, Outcome::NotRun, None, false);
    assert!(queue.complete(&stale, 152).is_err());
    let second = claim(&mut queue, "worker-b", 152);
    assert_eq!(second.lease.epoch, 2);
    assert_eq!(second.lease.attempt, 2);
    assert_ne!(second.lease.lease_id, first.lease.lease_id);
    assert!(matches!(
        queue.complete(&stale, 153).unwrap_err(),
        pm_verifier_contract::QueueError::StaleLease { .. }
    ));
    let fresh = receipt(&second, Outcome::NotRun, None, false);
    assert!(matches!(
        queue.complete(&fresh, 153).unwrap(),
        CompleteOutcome::Accepted { .. }
    ));

    // Completing after the lease deadline is refused too.
    let mut late_queue = VerifierQueue::in_memory(config(10, None));
    late_queue.enqueue(request("r-late"), 100).unwrap();
    let late_claim = claim(&mut late_queue, "worker-a", 100);
    let late_receipt = receipt(&late_claim, Outcome::NotRun, None, false);
    assert!(matches!(
        late_queue.complete(&late_receipt, 110).unwrap_err(),
        pm_verifier_contract::QueueError::LeaseExpired { .. }
    ));
    assert_eq!(late_queue.query("r-late").unwrap().receipt, None);
}

#[test]
fn receipt_replay_returns_same_receipt_and_different_content_conflicts() {
    let mut queue = VerifierQueue::in_memory(config(30, None));
    queue.enqueue(request("r1"), 100).unwrap();
    let claimed = claim(&mut queue, "worker-a", 100);
    let first = receipt(&claimed, Outcome::NotRun, None, false);
    let accepted = queue.complete(&first, 110).unwrap();
    assert_eq!(
        accepted,
        CompleteOutcome::Accepted {
            receipt: first.clone()
        }
    );
    // Lost-response replay of the identical receipt is a duplicate, not a new write.
    assert_eq!(
        queue.complete(&first, 111).unwrap(),
        CompleteOutcome::Duplicate {
            receipt: first.clone()
        }
    );
    // Same request with different receipt content conflicts.
    let mut changed = first.clone();
    changed.issued_by = "worker-b".into();
    assert!(matches!(
        queue.complete(&changed, 112).unwrap_err(),
        pm_verifier_contract::QueueError::ReceiptConflict { .. }
    ));
    let view = queue.query("r1").unwrap();
    assert_eq!(view.state, JobState::Completed);
    assert_eq!(view.receipt, Some(first));
    assert_eq!(view.attempts, 1);
}

#[test]
fn receipt_bindings_must_match_the_request() {
    let mut queue = VerifierQueue::in_memory(config(30, None));
    queue.enqueue(request("r1"), 100).unwrap();
    let claimed = claim(&mut queue, "worker-a", 100);
    for (field, mutate) in [
        (
            "project_id",
            (|r: &mut Receipt| r.project_id = "other".into()) as fn(&mut Receipt),
        ),
        ("bench_id", |r: &mut Receipt| r.bench_id = "other".into()),
        ("manifest_version", |r: &mut Receipt| {
            r.manifest_version = "9.9.9".into()
        }),
        ("work_id", |r: &mut Receipt| r.work_id = "work-2".into()),
        ("work_version", |r: &mut Receipt| r.work_version = 2),
        ("delivery_id", |r: &mut Receipt| {
            r.delivery_id = "del-2".into()
        }),
        ("capability", |r: &mut Receipt| {
            r.capability = "lean4:l2".into()
        }),
        ("environment_id", |r: &mut Receipt| {
            r.environment_id = "env-2".into()
        }),
        ("content_sha256", |r: &mut Receipt| {
            r.content_sha256 = "0".repeat(64)
        }),
    ] {
        let mut bad = receipt(&claimed, Outcome::NotRun, None, false);
        mutate(&mut bad);
        match queue.complete(&bad, 110).unwrap_err() {
            pm_verifier_contract::QueueError::BindingConflict { field: got } => {
                assert_eq!(got, field, "{field}");
            }
            other => panic!("{field}: expected BindingConflict, got {other:?}"),
        }
    }
    // Nothing was recorded while every receipt was rejected.
    assert_eq!(queue.query("r1").unwrap().receipt, None);
    let good = receipt(&claimed, Outcome::NotRun, None, false);
    assert!(queue.complete(&good, 110).is_ok());
}

#[test]
fn offline_queue_never_issues_a_verdict_but_controlled_executor_can() {
    // Offline default: no trusted executor configured.
    let mut offline = VerifierQueue::in_memory(QueueConfig::default());
    offline.enqueue(request("r1"), 100).unwrap();
    let claimed = claim(&mut offline, "worker-a", 100);
    let untrusted_pass = receipt(&claimed, Outcome::Passed, None, false);
    assert!(offline.complete(&untrusted_pass, 110).is_err());
    let claimed_forged = receipt(&claimed, Outcome::Passed, None, true);
    assert!(matches!(
        offline.complete(&claimed_forged, 110).unwrap_err(),
        pm_verifier_contract::QueueError::UntrustedVerdict { .. }
    ));
    let failed = receipt(
        &claimed,
        Outcome::Failed,
        Some(FailureClass::ProofRejected),
        true,
    );
    assert!(offline.complete(&failed, 110).is_err());
    // Only not_run is accepted offline.
    let not_run = receipt(&claimed, Outcome::NotRun, None, false);
    assert!(matches!(
        offline.complete(&not_run, 110).unwrap(),
        CompleteOutcome::Accepted { .. }
    ));
    assert_eq!(
        offline.query("r1").unwrap().receipt.unwrap().outcome,
        Outcome::NotRun
    );

    // Simulated controlled executor (explicit config, never the default).
    let mut controlled = VerifierQueue::in_memory(config(30, Some("exec-1")));
    controlled.enqueue(request("r2"), 100).unwrap();
    let claim2 = claim(&mut controlled, "exec-1", 100);
    let passed = receipt(&claim2, Outcome::Passed, None, true);
    assert!(matches!(
        controlled.complete(&passed, 110).unwrap(),
        CompleteOutcome::Accepted { .. }
    ));
    assert_eq!(
        controlled.query("r2").unwrap().receipt.unwrap().outcome,
        Outcome::Passed
    );

    // A different worker cannot borrow the trusted identity.
    controlled.enqueue(request("r3"), 100).unwrap();
    let claim3 = claim(&mut controlled, "exec-2", 100);
    let forged = receipt(&claim3, Outcome::Passed, None, true);
    assert!(matches!(
        controlled.complete(&forged, 110).unwrap_err(),
        pm_verifier_contract::QueueError::UntrustedVerdict { .. }
    ));
}

#[test]
fn outcome_and_failure_class_combinations_are_classified() {
    let mut queue = VerifierQueue::in_memory(config(30, Some("exec-1")));
    queue.enqueue(request("r1"), 100).unwrap();
    let claimed = claim(&mut queue, "exec-1", 100);
    for (outcome, class) in [
        (Outcome::Failed, None),
        (Outcome::Failed, Some(FailureClass::ResourceLimit)),
        (Outcome::InfraFault, Some(FailureClass::ProofRejected)),
        (Outcome::InfraFault, None),
        (Outcome::Passed, Some(FailureClass::Timeout)),
        (Outcome::NotRun, Some(FailureClass::Environment)),
    ] {
        let bad = receipt(&claimed, outcome, class, true);
        assert!(queue.complete(&bad, 110).is_err(), "{outcome:?}/{class:?}");
    }
    for (outcome, class) in [
        (Outcome::InfraFault, Some(FailureClass::ResourceLimit)),
        (Outcome::InfraFault, Some(FailureClass::Environment)),
        (Outcome::InfraFault, Some(FailureClass::Timeout)),
        (Outcome::Failed, Some(FailureClass::ProofRejected)),
        (Outcome::Passed, None),
        (Outcome::NotRun, None),
    ] {
        let mut q = VerifierQueue::in_memory(config(30, Some("exec-1")));
        q.enqueue(request("r"), 100).unwrap();
        let c = claim(&mut q, "exec-1", 100);
        let ok = receipt(&c, outcome, class, outcome != Outcome::NotRun);
        assert!(q.complete(&ok, 110).is_ok(), "{outcome:?}/{class:?}");
    }
}

#[test]
fn stale_lease_cannot_overwrite_a_newer_work_version() {
    let mut queue = VerifierQueue::in_memory(config(30, Some("exec-1")));
    let v1 = request("r-v1");
    let mut v2 = request("r-v2");
    v2.work_version = 2;
    queue.enqueue(v1, 100).unwrap();
    queue.enqueue(v2, 100).unwrap();
    let claim_v1 = claim(&mut queue, "exec-1", 100);
    let claim_v2 = claim(&mut queue, "exec-2", 100);
    let pass_v2 = receipt(&claim_v2, Outcome::Passed, None, true);
    // exec-2 must be trusted to issue a verdict; use trusted config only for exec-1,
    // so this receipt is rejected without touching the stored state.
    assert!(queue.complete(&pass_v2, 110).is_err());
    // A receipt from the old v1 lease carrying v2 bindings is a binding conflict.
    let mut stale = receipt(&claim_v1, Outcome::NotRun, None, false);
    stale.request_id = "r-v2".into();
    stale.work_version = 2;
    assert!(matches!(
        queue.complete(&stale, 110).unwrap_err(),
        pm_verifier_contract::QueueError::StaleLease { .. }
    ));
    assert_eq!(queue.query("r-v2").unwrap().receipt, None);
    assert_eq!(queue.query("r-v1").unwrap().state, JobState::Leased);
}

#[test]
fn queue_persists_across_restart_and_cleans_up_after_completion() {
    let dir = temp_dir("restart");
    {
        let mut queue = VerifierQueue::open(&dir).unwrap();
        queue.enqueue(request("r1"), 100).unwrap();
        queue.save().unwrap();
    }
    let claim = {
        let mut queue = VerifierQueue::open(&dir).unwrap();
        let claim = claim(&mut queue, "worker-a", 100);
        queue.save().unwrap();
        claim
    };
    // Simulated crash/restart between claim and completion: the lease is still
    // valid after reload, and a duplicated completion is idempotent.
    let mut queue = VerifierQueue::open(&dir).unwrap();
    let view = queue.query("r1").unwrap();
    assert_eq!(view.state, JobState::Leased);
    assert_eq!(view.lease.as_ref().unwrap().lease_id, claim.lease.lease_id);
    let done = receipt(&claim, Outcome::NotRun, None, false);
    assert!(matches!(
        queue.complete(&done, 120).unwrap(),
        CompleteOutcome::Accepted { .. }
    ));
    queue.save().unwrap();
    let reloaded = VerifierQueue::open(&dir).unwrap();
    assert_eq!(reloaded.query("r1").unwrap().state, JobState::Completed);
    assert_eq!(reloaded.receipt_count(), 1);
    drop(queue);
    let mut again = VerifierQueue::open(&dir).unwrap();
    assert_eq!(
        again.complete(&done, 121).unwrap(),
        CompleteOutcome::Duplicate { receipt: done }
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn queue_never_mutates_request_bindings() {
    let mut queue = VerifierQueue::in_memory(config(30, None));
    let original = request("r1");
    queue.enqueue(original.clone(), 100).unwrap();
    let claimed = claim(&mut queue, "worker-a", 100);
    assert_eq!(claimed.request, original);
    let done = receipt(&claimed, Outcome::NotRun, None, false);
    queue.complete(&done, 110).unwrap();
    let view = queue.query("r1").unwrap();
    // The stored request keeps its bindings; only queue/lease state changed.
    assert_eq!(view.request, original);
    assert_eq!(view.attempts, 1);
    assert!(view.lease.is_some());
    // The queue document has no PM-owned status fields.
    let value = serde_json::to_value(&view).unwrap();
    for forbidden in [
        "task_status",
        "delivery_status",
        "work_lease",
        "lease_epoch_work",
    ] {
        assert!(
            !value.to_string().contains(forbidden),
            "unexpected PM-owned field {forbidden}"
        );
    }
    let _ = json!({}); // keep serde_json Value import used in this test module
}

#[test]
fn parity_capability_matrix_stays_not_run_offline() {
    // The five verifier stages listed in docs/PARITY.md are bound and queued
    // verbatim, but the offline queue never produces a verdict for any of them.
    for capability in [
        "lean4:l1",
        "lean4:axioms",
        "lean4:module-build",
        "lean4:l2",
        "lean4:certificate",
    ] {
        let mut req = request(&format!("parity-{}", capability.replace(':', "-")));
        req.capability = capability.into();
        let previewed = preview(&serde_json::to_vec(&req).unwrap()).unwrap();
        assert_eq!(previewed["execution"], "not_run", "{capability}");
        assert_eq!(previewed["verdict"], Value::Null, "{capability}");

        let mut queue = VerifierQueue::in_memory(QueueConfig::default());
        queue.enqueue(req.clone(), 100).unwrap();
        let claimed = claim(&mut queue, "worker-a", 100);
        assert_eq!(claimed.request.capability, capability);
        let offline = receipt(&claimed, Outcome::NotRun, None, false);
        assert!(queue.complete(&offline, 110).is_ok(), "{capability}");
        let view = queue.query(&req.request_id).unwrap();
        assert_eq!(view.receipt.unwrap().outcome, Outcome::NotRun);
    }
}
