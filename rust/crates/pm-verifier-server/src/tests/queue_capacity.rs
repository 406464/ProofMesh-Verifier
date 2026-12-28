use super::*;
use pm_verifier_contract::{
    protocol::{Outcome, Receipt, MAX_ATTEMPTS_LIMIT, MAX_QUEUE_JOBS, MAX_QUEUE_RECEIPTS},
    queue::{JobState, QueueState, TrustPolicy},
};

#[tokio::test]
async fn byte_pressure_rejects_new_work_but_preserves_signed_completion_and_replay() {
    let td = tempfile::tempdir().unwrap();
    let cfg = static_test_app(td.path(), KEY_V1, Some("first"));
    // A legacy backlog below the job count limit, over the new reservation
    // budget at the maximum retry count. It must remain drainable.
    let mut legacy = QueueState::new(MAX_ATTEMPTS_LIMIT).unwrap();
    for n in 0..1024 {
        legacy
            .enqueue(serde_json::from_value(sample_job(&format!("waiting-{n}"), 'a')).unwrap())
            .unwrap();
    }
    let snapshot = serde_json::to_vec(&legacy).unwrap();
    std::fs::write(cfg.queue.queue_path(), &snapshot).unwrap();
    let router = build_router(cfg.clone());
    let payload = sample_lean_payload(
        "new-lean",
        "lean4:l1",
        "theorem goal : True := by trivial\n",
        false,
        None,
    );
    for (route, body) in [
        ("/v1/enqueue", sample_job("new", 'b')),
        ("/v1/enqueue-lean", payload.clone()),
    ] {
        let (code, _, response) =
            send_json(&router, Method::POST, route, Some(HOST_TOKEN), Some(body)).await;
        assert_eq!(code, Code::SERVICE_UNAVAILABLE, "{response}");
        assert_eq!(response["error"], "queue_capacity_exceeded");
        assert_eq!(std::fs::read(cfg.queue.queue_path()).unwrap(), snapshot);
    }
    let rejected: LeanPayload = serde_json::from_value(payload).unwrap();
    assert!(cfg.payloads.load(&rejected.request).unwrap().is_none());
    let (code, _, claim) =
        send_json(&router, Method::POST, "/v1/claim", Some(WORKER_TOKEN), None).await;
    assert_eq!(code, Code::OK, "{claim}");
    assert_eq!(claim["request"]["request_id"], "waiting-0");
    let mut receipt = make_receipt(&claim, "failed", Some("proof_rejected"));
    receipt["detail"] = json!("x".repeat(4096));
    for expected in ["completed", "replayed"] {
        let (code, _, body) = send_json(
            &router,
            Method::POST,
            "/v1/complete",
            Some(WORKER_TOKEN),
            Some(receipt.clone()),
        )
        .await;
        assert_eq!(code, Code::OK, "{body}");
        assert_eq!(body["status"], expected);
        assert_eq!(body["receipt"], receipt);
    }
    let restarted = build_router(static_test_app(td.path(), KEY_V2, Some("second")));
    let (code, headers, status) = send_json(
        &restarted,
        Method::POST,
        "/v1/status",
        Some(HOST_TOKEN),
        Some(json!({"request_id": "waiting-0"})),
    )
    .await;
    assert_eq!(code, Code::OK, "{status}");
    assert_eq!(kid_header(&headers), Some("first"));
    let signed: Value =
        serde_json::from_str(status["signed"]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(signed, receipt);
}

fn complete_job(q: &mut QueueState, id: &str, t: u64) -> Result<Receipt, QueueError> {
    let request: JobRequest = serde_json::from_value(sample_job(id, 'a')).unwrap();
    q.enqueue(request.clone())?;
    let lease = q.claim("worker", &[], t, 60)?.unwrap();
    let receipt =
        Receipt::from_request_and_lease(&request, &lease, Outcome::Passed, None, true, None);
    q.complete(
        receipt.clone(),
        &TrustPolicy::with_trusted_executor("worker")?,
        t,
    )?;
    Ok(receipt)
}

async fn capacity_evictions(router: &Router) -> u64 {
    let (code, _, stats) =
        send_json(router, Method::GET, "/v1/stats", Some(HOST_TOKEN), None).await;
    assert_eq!(code, Code::OK);
    stats["queue_metrics"]["capacity_evictions_total"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn full_history_evicts_past_grace_by_finish_time_then_id_and_reloads() {
    let td = tempfile::tempdir().unwrap();
    let mut cfg = static_test_app(td.path(), KEY_V1, Some("first"));
    Arc::get_mut(&mut cfg).unwrap().retention_secs = 21_600;
    let router = build_router(cfg.clone());
    let t = crate::http::now();
    let oldest = cfg
        .queue
        .transact(|q| {
            // Opposite enqueue and ID orders. The lexically first jobs finish later.
            complete_job(q, "z-old", t - cfg.min_query_grace_secs - 10)?;
            let oldest = complete_job(q, "y-old", t - cfg.min_query_grace_secs - 10)?;
            complete_job(q, "a-later", t - cfg.min_query_grace_secs)?;
            for n in 3..MAX_QUEUE_JOBS {
                complete_job(q, &format!("a-{n}"), t)?;
            }
            assert_eq!(q.receipts.len(), MAX_QUEUE_RECEIPTS);
            Ok(oldest)
        })
        .unwrap();
    cfg.signer
        .store_overwrite("y-old", &cfg.signer.sign(&oldest).unwrap())
        .unwrap();
    cfg.registry
        .lock()
        .unwrap()
        .record_submitter("y-old", Some("alice"));

    for (digest, expected, field, value) in [
        ('a', Code::OK, "status", "replayed"),
        ('b', Code::CONFLICT, "error", "request_conflict"),
    ] {
        let (code, _, body) = send_json(
            &router,
            Method::POST,
            "/v1/enqueue",
            Some(HOST_TOKEN),
            Some(sample_job("y-old", digest)),
        )
        .await;
        assert_eq!(code, expected, "{body}");
        assert_eq!(body[field], value);
    }
    assert_eq!(capacity_evictions(&router).await, 0);
    assert!(cfg.signer.load("y-old", &oldest).unwrap().is_some());

    let (code, _, body) = send_json(
        &router,
        Method::POST,
        "/v1/enqueue",
        Some(HOST_TOKEN),
        Some(sample_job("new", 'b')),
    )
    .await;
    assert_eq!(code, Code::OK, "{body}");
    assert_eq!(body["status"], "enqueued");
    assert_eq!(capacity_evictions(&router).await, 1);
    assert!(cfg.signer.load("y-old", &oldest).unwrap().is_none());
    assert!(!cfg
        .registry
        .lock()
        .unwrap()
        .submitters
        .contains_key("y-old"));
    for store in [&cfg.queue, &QueueStore::in_state_dir(td.path())] {
        store
            .read(|q| {
                assert_eq!(q.jobs.len(), MAX_QUEUE_JOBS);
                assert_eq!(q.receipts.len(), MAX_QUEUE_RECEIPTS - 1);
                assert!(!q.jobs.contains_key("y-old"));
                assert!(!q.receipts.contains_key("y-old"));
                assert!(q.status("z-old")?.receipt.is_some());
                assert_eq!(q.status("new")?.state, JobState::Queued);
                q.validate_invariants()
            })
            .unwrap();
    }
}

#[tokio::test]
async fn ttl_then_pressure_preserve_active_work_and_fresh_receipts() {
    let td = tempfile::tempdir().unwrap();
    let cfg = static_test_app(td.path(), KEY_V1, None);
    let router = build_router(cfg.clone());
    let t = crate::http::now();
    let lease = cfg
        .queue
        .transact(|q| {
            complete_job(q, "expired", t - cfg.retention_secs)?;
            complete_job(q, "past-grace", t - cfg.min_query_grace_secs)?;
            complete_job(q, "fresh", t)?;
            for n in 3..MAX_QUEUE_JOBS {
                q.enqueue(
                    serde_json::from_value(sample_job(&format!("active-{n}"), 'a')).unwrap(),
                )?;
            }
            Ok(q.claim("worker", &[], t, 600)?.unwrap())
        })
        .unwrap();

    for (id, evictions) in [("one", 0), ("two", 1)] {
        let payload = sample_lean_payload(
            id,
            "lean4:l1",
            "theorem goal : True := by trivial\n",
            false,
            None,
        );
        let (code, _, body) = send_json(
            &router,
            Method::POST,
            "/v1/enqueue-lean",
            Some(HOST_TOKEN),
            Some(payload),
        )
        .await;
        assert_eq!(code, Code::OK, "{body}");
        assert_eq!(capacity_evictions(&router).await, evictions);
        cfg.queue
            .read(|q| {
                assert_eq!(q.jobs.len(), MAX_QUEUE_JOBS);
                assert!(!q.jobs.contains_key("expired"));
                assert!(q.receipts.contains_key("fresh"));
                assert_eq!(q.receipts.contains_key("past-grace"), evictions == 0);
                assert_eq!(q.jobs["active-4"].state, JobState::Queued);
                assert_eq!(q.jobs["active-3"].active_lease.as_ref(), Some(&lease));
                assert_eq!(q.jobs[id].state, JobState::Queued);
                Ok(())
            })
            .unwrap();
    }
    let snapshot = std::fs::read(cfg.queue.queue_path()).unwrap();
    let (code, _, body) = send_json(
        &router,
        Method::POST,
        "/v1/enqueue",
        Some(HOST_TOKEN),
        Some(sample_job("blocked", 'a')),
    )
    .await;
    assert_eq!(code, Code::TOO_MANY_REQUESTS);
    assert_eq!(body["error"], "queue_capacity_exceeded");
    assert_eq!(std::fs::read(cfg.queue.queue_path()).unwrap(), snapshot);
    assert_eq!(capacity_evictions(&router).await, 1);
}

#[test]
fn query_grace_is_positive_bounded_and_compatible_with_retention() {
    use crate::parse_min_query_grace;
    assert_eq!(parse_min_query_grace(None, 21_600).unwrap(), 300);
    assert_eq!(parse_min_query_grace(Some("3600"), 0).unwrap(), 3600);
    assert_eq!(parse_min_query_grace(Some("1"), 1).unwrap(), 1);
    assert!(parse_min_query_grace(Some("31"), 30).is_err());
    for bad in ["0", "-1", "3601", "invalid", "18446744073709551616"] {
        assert!(parse_min_query_grace(Some(bad), 21_600).is_err());
    }
}

#[tokio::test]
async fn host_status_reads_fresh_signed_receipt_after_capacity_backpressure() {
    let td = tempfile::tempdir().unwrap();
    let cfg = static_test_app(td.path(), KEY_V1, Some("first"));
    let router = build_router(cfg.clone());
    cfg.queue
        .transact(|q| {
            for n in 0..MAX_QUEUE_JOBS {
                q.enqueue(serde_json::from_value(sample_job(&format!("job-{n}"), 'a')).unwrap())?;
            }
            Ok(())
        })
        .unwrap();

    // All slots are active. Check backpressure both before and after settlement.
    let blocked = || {
        send_json(
            &router,
            Method::POST,
            "/v1/enqueue",
            Some(HOST_TOKEN),
            Some(sample_job("blocked", 'b')),
        )
    };
    assert_eq!(blocked().await.0, Code::TOO_MANY_REQUESTS);
    let (code, _, claim) =
        send_json(&router, Method::POST, "/v1/claim", Some(WORKER_TOKEN), None).await;
    assert_eq!(code, Code::OK, "{claim}");
    assert_eq!(claim["request"]["request_id"], "job-0");
    let receipt = make_receipt(&claim, "passed", None);
    let (code, _, done) = send_json(
        &router,
        Method::POST,
        "/v1/complete",
        Some(WORKER_TOKEN),
        Some(receipt.clone()),
    )
    .await;
    assert_eq!(code, Code::OK, "{done}");
    assert_eq!(done["status"], "completed");
    let receipt: Receipt = serde_json::from_value(receipt).unwrap();
    let original = cfg.signer.load("job-0", &receipt).unwrap().unwrap();
    let snapshot = std::fs::read(cfg.queue.queue_path()).unwrap();
    let (code, _, body) = blocked().await;
    assert_eq!(code, Code::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["error"], "queue_capacity_exceeded");
    assert_eq!(std::fs::read(cfg.queue.queue_path()).unwrap(), snapshot);
    assert_eq!(capacity_evictions(&router).await, 0);

    // Rotate keys before the first Host read so re-signing cannot mask sidecar loss.
    let restarted = build_router(static_test_app(td.path(), KEY_V2, Some("second")));
    let (code, headers, status) = send_json(
        &restarted,
        Method::POST,
        "/v1/status",
        Some(HOST_TOKEN),
        Some(json!({"request_id": "job-0"})),
    )
    .await;
    assert_eq!(code, Code::OK, "{status}");
    assert_eq!(status["state"], "completed");
    assert_eq!(status["request"], claim["request"]);
    assert_eq!(kid_header(&headers), Some("first"));
    assert_eq!(status["signed"], json!(original));
    assert_eq!(
        serde_json::from_str::<Receipt>(&original.payload).unwrap(),
        receipt
    );
    let mut mac = Hmac::<Sha256>::new_from_slice(KEY_V1.as_bytes()).unwrap();
    mac.update(SIGNING_DOMAIN);
    mac.update(original.payload.as_bytes());
    mac.verify_slice(&hex::decode(original.mac).unwrap())
        .unwrap();
}

#[tokio::test]
async fn failed_byte_reservation_rolls_back_eviction_and_signed_receipt() {
    let td = tempfile::tempdir().unwrap();
    let cfg = static_test_app(td.path(), KEY_V1, None);
    let router = build_router(cfg.clone());
    // A legacy snapshot may have more active work than the byte budget permits.
    let mut legacy = QueueState::new(MAX_ATTEMPTS_LIMIT).unwrap();
    let receipt = complete_job(
        &mut legacy,
        "keep",
        crate::http::now() - cfg.min_query_grace_secs,
    )
    .unwrap();
    cfg.signer
        .store_overwrite("keep", &cfg.signer.sign(&receipt).unwrap())
        .unwrap();
    for n in 1..MAX_QUEUE_JOBS {
        legacy
            .enqueue(serde_json::from_value(sample_job(&format!("active-{n}"), 'a')).unwrap())
            .unwrap();
    }
    let snapshot = serde_json::to_vec(&legacy).unwrap();
    std::fs::write(cfg.queue.queue_path(), &snapshot).unwrap();
    let (code, _, body) = send_json(
        &router,
        Method::POST,
        "/v1/enqueue",
        Some(HOST_TOKEN),
        Some(sample_job("blocked", 'a')),
    )
    .await;
    assert_eq!(code, Code::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "queue_capacity_exceeded");
    assert_eq!(std::fs::read(cfg.queue.queue_path()).unwrap(), snapshot);
    assert!(cfg.signer.load("keep", &receipt).unwrap().is_some());
    assert_eq!(capacity_evictions(&router).await, 0);
}
