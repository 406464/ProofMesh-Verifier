//! Public participant protocol. Only the bridge talks to the signed queue.
//! Keep the Docker worker ID and plan format stable across a live role change.
use super::*;
use axum::{
    body::Bytes,
    extract::OriginalUri,
    response::{IntoResponse, Response},
};
use pm_verifier_contract::protocol::format_lease_id;

#[derive(Default)]
pub(super) struct Session {
    pub last_seen: u64,
    ready: bool,
    send_memory_mb: bool,
    active: Option<Assignment>,
}

struct Assignment {
    request: Request,
    lease: ExecutionLease,
    probe: bool,
    claimed: bool,
    client_sets_memory: bool,
}

impl Assignment {
    fn wire_lease(&self, id: &str) -> ExecutionLease {
        ExecutionLease {
            worker_id: id.to_owned(),
            ..self.lease.clone()
        }
    }

    fn check(&self, id: &str, r: &Receipt) -> Result<(), Code> {
        let expected = Receipt::from_request_and_lease(
            &self.request,
            &self.wire_lease(id),
            r.outcome,
            r.failure_class,
            matches!(r.outcome, Outcome::Passed | Outcome::Failed),
            r.detail.clone(),
        );
        if !self.claimed || r.outcome == Outcome::NotRun || r.validate().is_err() || r != &expected
        {
            return Err(Code::CONFLICT);
        }
        Ok(())
    }
}

fn probe(now: u64) -> (Request, ExecutionLease, LeanPayloadReply) {
    let mut random = [0; 8];
    getrandom::getrandom(&mut random).expect("operating system randomness");
    let seq = u64::from_le_bytes(random).max(1);
    let id = format!("probe-{seq}");
    let signature = format!("theorem participant_probe : {} + 1 > 0", seq % 1000);
    let source = format!("import Mathlib\n{signature} := by decide\n");
    let request = Request {
        schema_version: 1,
        request_id: id.clone(),
        project_id: "probe".into(),
        bench_id: "lean4-proof".into(),
        manifest_version: "1".into(),
        work_id: id.clone(),
        work_version: 1,
        delivery_id: id.clone(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        content_sha256: hex::encode(Sha256::digest(source.as_bytes())),
    };
    let lease = ExecutionLease {
        request_id: id,
        worker_id: "probe".into(),
        lease_id: format_lease_id(seq),
        epoch: 1,
        attempt: 1,
        acquired_at: now,
        expires_at: now + 120,
    };
    let payload = LeanPayloadReply {
        request: request.clone(),
        source,
        signatures: vec![signature],
        allowed_imports: BTreeSet::from(["Mathlib".into()]),
        target_module: None,
    };
    (request, lease, payload)
}

async fn forward_draft(
    s: &BridgeServer,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, Code> {
    let draft = s.draft.as_ref().ok_or(Code::SERVICE_UNAVAILABLE)?;
    let mut request = s
        .http
        .post(format!("{}{path}", draft.url))
        .bearer_auth(bearer(headers)?)
        .header("content-type", "application/json")
        .body(body);
    for value in headers.get_all("x-pm-draft-capabilities") {
        request = request.header("x-pm-draft-capabilities", value);
    }
    let reply = request.send().await.map_err(|_| Code::BAD_GATEWAY)?;
    let mut response = Response::builder().status(reply.status());
    for name in ["content-type", "x-plan-file"] {
        if let Some(value) = reply.headers().get(name) {
            response = response.header(name, value);
        }
    }
    response
        .body(axum::body::Body::from(
            reply.bytes().await.map_err(|_| Code::BAD_GATEWAY)?,
        ))
        .map_err(|_| Code::BAD_GATEWAY)
}

pub(super) async fn dispatch(
    State(s): State<App>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Code> {
    let token = bearer(&headers)?;
    if !token.starts_with("pmt_") {
        return Err(Code::UNAUTHORIZED);
    }
    // This is the existing /v1/draft/enroll identity, also pinned in Compose.
    let id = hex::encode(Sha256::digest(token.as_bytes()));
    let worker = format!("draft-{}", &id[..12]);
    let path = uri.path();
    let caller = s.authenticate(&headers).await?;
    let key = (caller.member_id.clone(), worker.clone());
    if !caller.participant_trusted {
        {
            let mut st = s.state.lock().unwrap();
            st.participants.remove(&id);
            st.workers.remove(&key);
        }
        return forward_draft(&s, path, &headers, body).await;
    }
    let handle_slot = {
        let mut st = s.state.lock().unwrap();
        st.reap(now_secs());
        if st.participants.len() >= MAX_WORKERS && !st.participants.contains_key(&id) {
            return Err(Code::TOO_MANY_REQUESTS);
        }
        st.participants.entry(id.clone()).or_default().clone()
    };
    let mut session = handle_slot.try_lock().map_err(|_| Code::CONFLICT)?;
    let now = now_secs();
    if session
        .active
        .as_ref()
        .is_some_and(|a| a.lease.expires_at <= now)
    {
        session.active = None;
        session.ready = false;
        s.state
            .lock()
            .unwrap()
            .record(&key, Outcome::InfraFault, now);
    }
    if session.active.is_none() && now.saturating_sub(session.last_seen) >= 120 {
        session.ready = false;
    }
    let cooling = s.state.lock().unwrap().cooling(&key, now);
    if path == "/v1/draft/enroll" {
        let ready = session.ready && !cooling && s.trusted.is_some();
        return Ok(Json(json!({"worker_id":id,"ready":ready,"trusted":true})).into_response());
    }
    let up = s.trusted.as_ref().ok_or(Code::SERVICE_UNAVAILABLE)?;
    session.last_seen = now;
    let result = handle(
        &s,
        up,
        &mut session,
        &id,
        &key,
        path,
        &headers,
        body,
        cooling,
    )
    .await;
    let mut st = s.state.lock().unwrap();
    if st
        .participants
        .get(&id)
        .is_some_and(|slot| Arc::ptr_eq(slot, &handle_slot))
    {
        st.workers.insert(
            key,
            LegacyWorker {
                member_id: caller.member_id,
                worker_id: worker,
                participant: true,
                worker_version: "participant".into(),
                last_heartbeat_at: now,
                trusted: true,
                max_concurrency: 1,
                active_jobs: i32::from(session.active.is_some()),
                participant_shared_drafts: false,
                selfcheck_id: session.ready.then(|| "l1".to_owned()),
            },
        );
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    s: &BridgeServer,
    up: &TrustedUpstream,
    session: &mut Session,
    id: &str,
    key: &WorkerKey,
    path: &str,
    headers: &HeaderMap,
    body: Bytes,
    cooling: bool,
) -> Result<Response, Code> {
    let now = now_secs();
    if path == "/v1/draft/plan" {
        if session.active.is_some() {
            return Err(Code::CONFLICT);
        }
        if cooling {
            return Err(Code::TOO_MANY_REQUESTS);
        }
        let probing = !session.ready;
        let (request, lease, payload) = if probing {
            probe(now)
        } else {
            let Some(job) = s.claim_trusted_once(up).await? else {
                return Ok(Code::NO_CONTENT.into_response());
            };
            job
        };
        if !probing {
            audit("assigned", key, &lease, None);
        }
        if request.environment_id != "lean436"
            || request.capability != "lean4:l1"
            || payload.target_module.is_some()
        {
            return Err(Code::BAD_GATEWAY);
        }
        let name = hex::encode(Sha256::digest(request.request_id.as_bytes()));
        let mut plan = json!({"request":request,"source":payload.source,
            "signatures":payload.signatures,"allowed_imports":payload.allowed_imports});
        let client_sets_memory = headers
            .get_all("x-pm-draft-capabilities")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim() == "client-memory-mb");
        // Match pm-draft-server: older plans reject unknown fields. Only
        // supply memory after a failed probe on a non-advertising client.
        if session.send_memory_mb && !client_sets_memory {
            plan["memory_mb"] = json!(8192);
        }

        session.active = Some(Assignment {
            request,
            lease,
            probe: probing,
            claimed: false,
            client_sets_memory,
        });
        return Ok(([("x-plan-file", name)], Json(plan)).into_response());
    }
    let job = session.active.as_mut().ok_or(Code::CONFLICT)?;
    match path {
        "/v1/claim" if !job.claimed => {
            job.claimed = true;
            Ok(Json(json!({"request":job.request,"lease":job.wire_lease(id)})).into_response())
        }
        "/v1/renew" if job.claimed => {
            let v: Value = serde_json::from_slice(&body).map_err(|_| Code::BAD_REQUEST)?;
            if v["request_id"] != job.request.request_id || v["lease_id"] != job.lease.lease_id {
                return Err(Code::CONFLICT);
            }
            if job.probe {
                job.lease.expires_at = now + 120;
            } else {
                match s.renew_trusted(&job.lease).await {
                    Ok(lease) => job.lease = lease,
                    Err(code) => {
                        if code == Code::CONFLICT {
                            session.active = None;
                        }
                        return Err(code);
                    }
                }
            }
            Ok(Json(job.wire_lease(id)).into_response())
        }
        "/v1/complete" => {
            let mut receipt: Receipt =
                serde_json::from_slice(&body).map_err(|_| Code::BAD_REQUEST)?;
            job.check(id, &receipt)?;
            if job.probe {
                if receipt.outcome == Outcome::InfraFault && !job.client_sets_memory {
                    session.send_memory_mb = true;
                }
                session.ready = receipt.outcome == Outcome::Passed;
                if !session.ready {
                    s.state
                        .lock()
                        .unwrap()
                        .record(key, Outcome::InfraFault, now);
                }
            } else {
                receipt.worker_id = job.lease.worker_id.clone();
                let completed = s.complete_trusted(key, &job.lease, &receipt).await;
                if completed.is_ok() && receipt.outcome == Outcome::InfraFault {
                    session.ready = false;
                }
                session.active = None;
                completed?;
                return Ok(Code::NO_CONTENT.into_response());
            }
            let failed_probe = job.probe && !session.ready;
            session.active = None;
            if failed_probe {
                return Err(Code::UNPROCESSABLE_ENTITY);
            }
            Ok(Code::NO_CONTENT.into_response())
        }
        _ => Err(Code::CONFLICT),
    }
}
