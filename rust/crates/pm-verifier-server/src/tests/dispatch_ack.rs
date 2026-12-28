use super::*;

const KEY: &str = "x-pm-dispatch-id";
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccc";
const CLAIM: &str = "/v1/resource-claim";
const LOOKUP: &str = "/v1/dispatch-ack";
const START: &str = "/v1/start";

async fn ready(router: &Router, token: &str, config: &str, slots: u8) {
    let (code,_,reply) = send_json(router,Method::POST,"/v1/capacity",Some(token),
        Some(json!({"protocol":1,"available_slots":slots,"max_slots":2,"reason":"ready","config_id":config,"mathlib":true}))).await;
    assert_eq!(code, Code::OK, "{reply}");
    assert_eq!(reply["dispatch_ack"], true);
}

async fn call(
    router: &Router,
    token: &str,
    path: &str,
    key: &str,
    body: Option<Value>,
    expected: Code,
) -> Value {
    let (code, _, reply) =
        send_req(router, Method::POST, path, Some(token), &[(KEY, key)], body).await;
    assert_eq!(code, expected, "{path}: {reply}");
    reply
}

fn binding(job: &Value) -> Value {
    json!({"request_id":job["request"]["request_id"],"lease_id":job["lease"]["lease_id"]})
}

async fn enqueue(router: &Router, id: &str, cap: &str) {
    let payload = sample_lean_payload(id, cap, "theorem goal : True := by trivial\n", false, None);
    let (code, _, reply) = send_json(
        router,
        Method::POST,
        "/v1/enqueue-lean",
        Some(HOST_TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(code, Code::OK, "{reply}");
}

#[tokio::test]
async fn lookup_only_recovers_the_named_unstarted_slot_and_never_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let app = static_test_app(dir.path(), KEY_V1, None);
    let router = build_router(app.clone());
    let token = WORKER_TOKEN;
    ready(&router, token, "config-id", 2).await;
    enqueue(&router, "job-t", "lean4:l1").await;
    enqueue(&router, "job-d", "lean4:l1-draft").await;
    let get = |path, key| call(&router, token, path, key, None, Code::OK);
    assert!(get(LOOKUP, A).await.is_null());
    let first = get(CLAIM, A).await;
    assert_eq!(first["request"]["request_id"], "job-t");
    call(&router, token, CLAIM, A, None, Code::CONFLICT).await;
    assert!(get(LOOKUP, B).await.is_null());
    let other = get(CLAIM, B).await;
    assert_eq!(other["request"]["request_id"], "job-d");
    ready(&router, token, "config-id", 2).await;
    let (a, b, c) = tokio::join!(get(LOOKUP, A), get(LOOKUP, B), get(LOOKUP, A));
    assert_eq!(a, first);
    assert_eq!(b, other);
    assert_eq!(c, first);
    let (_, _, stats) = send_json(&router, Method::GET, "/v1/stats", Some(HOST_TOKEN), None).await;
    assert_eq!(stats["busy_slots"], 2);
    for (job, key) in [(&first, A), (&other, B)] {
        let start = |nonce, code| call(&router, token, START, nonce, Some(binding(job)), code);
        let (a, b) = tokio::join!(start(C, Code::OK), start(C, Code::OK));
        assert_eq!(a["status"], "started");
        assert_eq!(b, a);
        assert!(get(LOOKUP, key).await.is_null());
        start(key, Code::CONFLICT).await;
        assert_eq!(
            send_json(
                &router,
                Method::POST,
                START,
                Some(token),
                Some(binding(job))
            )
            .await
            .0,
            Code::CONFLICT
        );
        let receipt = make_receipt(job, "passed", None);
        assert_eq!(
            send_json(
                &router,
                Method::POST,
                "/v1/complete",
                Some(token),
                Some(receipt)
            )
            .await
            .0,
            Code::OK
        );
        start(C, Code::CONFLICT).await;
        assert!(get(LOOKUP, key).await.is_null());
    }
    let (_, _, stats) = send_json(&router, Method::GET, "/v1/stats", Some(HOST_TOKEN), None).await;
    assert_eq!(stats["busy_slots"], 0);
    app.queue
        .read(|q| {
            assert_eq!(q.jobs["job-t"].attempts, 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn wrong_scope_drain_config_rotation_and_decline_reject_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let router = build_router(static_test_app(dir.path(), KEY_V1, None));
    let token = WORKER_TOKEN;
    ready(&router, token, "config-01", 1).await;
    enqueue(&router, "scoped", "lean4:l1").await;
    let first = call(&router, token, CLAIM, A, None, Code::OK).await;
    assert_eq!(first["request"]["request_id"], "scoped");
    let (code, _, value) = send_req(
        &router,
        Method::POST,
        LOOKUP,
        Some(token),
        &[
            (KEY, A),
            ("x-pm-worker-id", "worker-1"),
            ("x-pm-capability", "lean4:l1"),
            ("x-pm-environment", "lean436"),
            ("x-pm-lean-modules", "Init"),
        ],
        None,
    )
    .await;
    assert_eq!(code, Code::OK);
    assert!(value.is_null());
    ready(&router, token, "config-01", 0).await;
    call(&router, token, LOOKUP, A, None, Code::CONFLICT).await;
    ready(&router, token, "config-02", 1).await;
    ready(&router, token, "config-01", 1).await;
    assert!(call(&router, token, LOOKUP, A, None, Code::OK)
        .await
        .is_null());
    let mut decline = binding(&first);
    decline["reason"] = json!("temporary");
    assert_eq!(
        send_json(
            &router,
            Method::POST,
            "/v1/decline",
            Some(token),
            Some(decline)
        )
        .await
        .0,
        Code::OK
    );
    call(
        &router,
        token,
        START,
        B,
        Some(binding(&first)),
        Code::CONFLICT,
    )
    .await;
    assert!(call(&router, token, LOOKUP, A, None, Code::OK)
        .await
        .is_null());
}

#[tokio::test]
async fn lookup_requires_a_single_valid_id_and_worker_listener() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = static_test_app(dir.path(), KEY_V1, None);
    let worker = build_worker_router(cfg.clone());
    let internal = build_internal_router(cfg);
    let token = WORKER_TOKEN;
    ready(&worker, token, "config-id", 1).await;
    call(&internal, token, LOOKUP, A, None, Code::NOT_FOUND).await;
    call(&worker, HOST_TOKEN, LOOKUP, A, None, Code::UNAUTHORIZED).await;
    assert_eq!(
        send_json(&worker, Method::POST, LOOKUP, None, None).await.0,
        Code::UNAUTHORIZED
    );
    assert_eq!(
        send_json(&worker, Method::POST, LOOKUP, Some(token), None)
            .await
            .0,
        Code::BAD_REQUEST
    );
    for path in [CLAIM, LOOKUP] {
        for invalid in ["", "bad-id", "gggggggggggggggggggggggggggggggg"] {
            call(&worker, token, path, invalid, None, Code::BAD_REQUEST).await;
        }
        assert_eq!(
            send_req(
                &worker,
                Method::POST,
                path,
                Some(token),
                &[(KEY, A), (KEY, A)],
                None
            )
            .await
            .0,
            Code::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn recovery_is_bound_to_the_pat_even_when_siblings_share_a_member() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Mutex::new(MockHostState::default()));
    let one = "pmt_dispatch_first_0123456789abcdef";
    let two = "pmt_dispatch_other_0123456789abcdef";
    for token in [one, two] {
        host.lock().unwrap().tokens.insert(
            token.into(),
            ("bob".into(), vec!["trusted_verifier".into()]),
        );
    }
    let cfg = unified_test_app(dir.path(), spawn_mock_host(host).await, 1, false);
    let worker = build_worker_router(cfg.clone());
    for token in [one, two] {
        ready(&worker, token, "config-id", 1).await;
    }
    let probe = call(&worker, one, CLAIM, A, None, Code::OK).await;
    assert!(probe["request"]["request_id"]
        .as_str()
        .unwrap()
        .starts_with("probe-"));
    assert!(call(&worker, two, LOOKUP, A, None, Code::OK)
        .await
        .is_null());
    assert_eq!(call(&worker, one, LOOKUP, A, None, Code::OK).await, probe);
    let action = |key, code| call(&worker, one, START, key, Some(binding(&probe)), code);
    action(B, Code::OK).await;
    action(B, Code::OK).await;
    action(C, Code::CONFLICT).await;
    assert!(call(&worker, one, LOOKUP, A, None, Code::OK)
        .await
        .is_null());
    let reg = cfg.registry.lock().unwrap();
    let w = &reg.workers[&pat_worker_id(one)];
    assert!(!w.trusted_ready && !w.canary_verified);
    assert_eq!(w.jobs_completed, 0);
}

#[tokio::test]
async fn restart_drops_recovery_keys_and_keeps_started_lease_fenced() {
    let dir = tempfile::tempdir().unwrap();
    let token = WORKER_TOKEN;
    for started in [false, true] {
        let path = dir
            .path()
            .join(if started { "started" } else { "assigned" });
        std::fs::create_dir(&path).unwrap();
        let app = static_test_app(&path, KEY_V1, None);
        let router = build_router(app.clone());
        ready(&router, token, "config-id", 1).await;
        enqueue(&router, "restart", "lean4:l1").await;
        let job = call(&router, token, CLAIM, A, None, Code::OK).await;
        if started {
            call(&router, token, START, B, Some(binding(&job)), Code::OK).await;
        }
        let snapshot = std::fs::read_to_string(app.queue.queue_path()).unwrap();
        assert!(!snapshot.contains("\"ack\""));
        drop(router);
        drop(app);
        let after = build_router(static_test_app(&path, KEY_V1, None));
        ready(&after, token, "config-id", 1).await;
        assert!(call(&after, token, LOOKUP, A, None, Code::OK)
            .await
            .is_null());
        if started {
            call(&after, token, START, B, Some(binding(&job)), Code::CONFLICT).await;
        }
        assert!(call(&after, token, CLAIM, C, None, Code::OK)
            .await
            .is_null());
    }
}
