//! Bounded recovery only after a positive server negotiation. A lost claim
//! response is resolved via a read-only route. It is never re-POSTed to the
//! scheduler. Starts use a fresh key, independent from the claim.
use super::*;
use reqwest::blocking::RequestBuilder;

const OPERATION: &str = "x-pm-dispatch-id";

fn new_id() -> Result<String, ServiceError> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| ServiceError::Unavailable("OS entropy unavailable"))?;
    Ok(hex::encode(bytes))
}

pub(super) fn prepare_claim(
    req: RequestBuilder,
    enabled: bool,
) -> Result<(RequestBuilder, Option<RequestBuilder>), ServiceError> {
    if !enabled {
        return Ok((req, None));
    }
    let claim = req.header(OPERATION, new_id()?);
    let lookup = claim.try_clone().ok_or(ServiceError::Transport)?;
    Ok((claim, Some(lookup)))
}

fn wait_for_retry(retry: &mut Retry, err: &ServiceError, shutdown: &ShutdownControl) -> bool {
    if shutdown.phase() != ShutdownPhase::Running {
        return false;
    }
    let Some(delay) = retry.fast_delay(err) else {
        return false;
    };
    sleep_interruptible(delay, shutdown);
    shutdown.phase() == ShutdownPhase::Running
}

pub(super) fn recover_claim(
    result: Result<ClaimResponse, ServiceError>,
    original: Option<RequestBuilder>,
    client: &Client,
    cfg: &ServiceConfig,
    shutdown: &ShutdownControl,
    retry: &mut Retry,
) -> Result<ClaimResponse, ServiceError> {
    let (first, original) = match (result, original) {
        (Err(err), Some(original)) => (err, original),
        (result, _) => return result,
    };
    let mut err = first.clone();
    if !wait_for_retry(retry, &err, shutdown) {
        return Err(err);
    }
    let url = cfg
        .base
        .join("v1/dispatch-ack")
        .map_err(|_| ServiceError::Config("invalid dispatch endpoint"))?;
    let mut req = original.build().map_err(|_| ServiceError::Transport)?;
    // Keep exactly the worker, capability and module set offered by this slot.
    // A separate poll can be updating the shared module inventory concurrently.
    let headers = req.headers_mut();
    headers.remove("x-pm-wait-secs");
    headers.remove("x-pm-display-name-hex");
    loop {
        let lookup = retry.request(client.post(url.clone()).headers(headers.clone()))?;
        match run_until_force_stop(shutdown, move || execute_claim_request(lookup)) {
            // A miss must not reset a repeated gateway failure's retry budget.
            InterruptibleOp::Completed(Ok(ClaimResponse::Empty))
            | InterruptibleOp::Completed(Err(ServiceError::HttpStatus(404 | 405 | 501))) => {
                return Err(first)
            }
            InterruptibleOp::Completed(Ok(response)) => return Ok(response),
            InterruptibleOp::Completed(Err(e)) => err = e,
            InterruptibleOp::ForceStopped | InterruptibleOp::Disconnected => {
                return Err(ServiceError::Transport)
            }
        }
        if !wait_for_retry(retry, &err, shutdown) {
            return Err(err);
        }
    }
}

fn send_action(
    req: RequestBuilder,
    expected: &'static str,
    recoverable: bool,
) -> Result<(), ServiceError> {
    let response = req.send().map_err(|err| {
        if recoverable {
            transport_error(err)
        } else {
            ServiceError::Transport
        }
    })?;
    if response.status().as_u16() == 409 {
        return Err(ServiceError::LeaseLost);
    }
    let response = check_status(response)?;
    let invalid = ServiceError::Decode("lease transition");
    if response.status().as_u16() != 200 {
        return Err(invalid);
    }
    let value = response
        .json::<serde_json::Value>()
        .map_err(|err| retry::decode_error(err, invalid.clone()))?;
    if value["status"] != expected {
        return Err(invalid);
    }
    Ok(())
}

pub(super) fn post_lease_action(
    client: &Client,
    cfg: &ServiceConfig,
    endpoint: &str,
    lease: &ExecutionLease,
    extra: serde_json::Value,
    shutdown: &ShutdownControl,
    negotiated_start: Option<&RenewControl>,
) -> Result<(), ServiceError> {
    let url = cfg
        .base
        .join(endpoint)
        .map_err(|_| ServiceError::Config("invalid lease endpoint"))?;
    let mut body = json!({ "request_id": lease.request_id, "lease_id": lease.lease_id });
    if let (Some(dst), Some(src)) = (body.as_object_mut(), extra.as_object()) {
        dst.extend(src.clone());
    }
    let mut req = client.post(url).bearer_auth(&cfg.token).json(&body);
    let expected = if endpoint == "v1/start" {
        "started"
    } else {
        "declined"
    };
    let control = negotiated_start.filter(|_| endpoint == "v1/start");
    let enabled = control.is_some();
    if enabled {
        req = req.header(OPERATION, new_id()?);
    }
    let mut retry = Retry::default();
    loop {
        let attempt = retry.request(req.try_clone().ok_or(ServiceError::Transport)?)?;
        let err =
            match run_until_force_stop(shutdown, move || send_action(attempt, expected, enabled)) {
                InterruptibleOp::Completed(Ok(())) => return Ok(()),
                InterruptibleOp::Completed(Err(err)) => err,
                InterruptibleOp::ForceStopped | InterruptibleOp::Disconnected => {
                    return Err(ServiceError::Transport)
                }
            };
        let Some(control) = control else {
            return Err(err);
        };
        if !wait_for_retry(&mut retry, &err, shutdown) {
            return Err(err);
        }
        match control.state.load(Ordering::Acquire) {
            RENEW_UNAUTHORIZED => return Err(ServiceError::Unauthorized),
            RENEW_LOST => return Err(ServiceError::LeaseLost),
            _ => {}
        }
    }
}
