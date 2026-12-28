//! Optional recovery of a lost dispatch response. This endpoint never calls
//! the scheduler. It can only read a still-unstarted lease for the very same
//! authenticated worker, operation and capacity generation.
use super::*;
use sha2::{Digest, Sha256};

const OPERATION: &str = "x-pm-dispatch-id";
type Key = [u8; 32];

fn invalid() -> ApiError {
    ApiError::new(Code::BAD_REQUEST, "invalid_dispatch_id")
}

fn operation(
    headers: &HeaderMap,
    identity: &WorkerIdentity,
    kind: &str,
) -> Result<Option<Key>, ApiError> {
    let mut values = headers.get_all(OPERATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let value = value.to_str().map_err(|_| invalid())?;
    if values.next().is_some()
        || value.len() != 32
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    // Include the full PAT identity even when two worker IDs share a prefix.
    let bytes = serde_json::to_vec(&(
        kind,
        value,
        &identity.worker_id,
        &identity.raw_pat_hash,
        &identity.member_id,
        identity.trusted,
        identity.is_static,
    ))
    .map_err(|_| invalid())?;
    Ok(Some(Sha256::digest(bytes).into()))
}

pub(super) fn start_key(
    headers: &HeaderMap,
    identity: &WorkerIdentity,
) -> Result<Option<Key>, ApiError> {
    operation(headers, identity, "start")
}

pub(super) fn claim_key(
    headers: &HeaderMap,
    identity: &WorkerIdentity,
    generation: u64,
) -> Result<Option<Key>, ApiError> {
    let Some(op) = operation(headers, identity, "resource-claim")? else {
        return Ok(None);
    };
    let scope = serde_json::to_vec(&(
        op,
        generation,
        worker_lean_modules(headers)?,
        worker_supports_allow_sorry(headers, identity),
    ))
    .map_err(|_| invalid())?;
    Ok(Some(Sha256::digest(scope).into()))
}

fn current_generation(cfg: &Config, identity: &WorkerIdentity) -> Result<u64, ApiError> {
    if cfg
        .quarantine
        .is_identity_quarantined(&identity.worker_id, identity.member_id.as_deref())
    {
        return Err(ApiError::new(Code::FORBIDDEN, "worker_quarantined"));
    }
    let reg = cfg.registry.lock().unwrap();
    let t = now();
    reg.workers
        .get(&identity.worker_id)
        .filter(|w| {
            w.capacity_config_id.is_some()
                && w.accepts_generation(w.capacity_generation, t)
                && w.compat.is_none()
                && !w.is_cooling(t)
                && !w.is_chronically_degraded()
        })
        .map(|w| w.capacity_generation)
        .ok_or_else(|| ApiError::new(Code::CONFLICT, "capacity_required"))
}

pub(super) async fn lookup(
    State(cfg): State<App>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let identity = cfg
        .auth
        .authenticate_worker_with_max_age(&headers, FRESH_AUTH_BEFORE_DISPATCH_MAX_AGE)
        .await
        .map_err(|status| ApiError::new(status, "unauthorized"))?;
    check_specialized_scope_headers(&cfg, &headers, &identity)?;
    let generation = current_generation(&cfg, &identity)?;
    let key = claim_key(&headers, &identity, generation)?.ok_or_else(invalid)?;
    let worker = &identity.worker_id;
    let mut found = {
        let reg = cfg.registry.lock().unwrap();
        reg.workers
            .get(worker)
            .and_then(|w| w.synthetic.as_ref())
            .filter(|job| {
                job.claimed
                    && !job.started
                    && job.config_id.is_some()
                    && job.ack == Some(key)
                    && job.lease.worker_id == *worker
                    && job.lease.expires_at > now()
            })
            .map(|job| (job.request.clone(), job.lease.clone()))
    };
    if found.is_none() && cfg.supports_draft_queue() {
        found = cfg
            .draft_queue
            .lock()
            .unwrap()
            .lookup_resource_claim(worker, key, now());
    }
    if found.is_none() && identity.trusted {
        let wid = worker.clone();
        found = run_blocking(cfg.clone(), move |c| {
            c.queue.read(|q| q.lookup_resource_claim(&wid, key, now()))
        })
        .await?;
    }
    let Some((request, lease)) = found else {
        return Ok(Json(Value::Null));
    };
    if current_generation(&cfg, &identity)? != generation || lease.expires_at <= now() {
        return Err(ApiError::new(Code::CONFLICT, "stale_lease"));
    }
    Ok(Json(json!({"request":request,"lease":lease})))
}
