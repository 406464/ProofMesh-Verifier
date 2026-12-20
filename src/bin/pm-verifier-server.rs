//! Standalone v1 queue. The Host cannot acquire leases or publish verdicts.
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header, StatusCode as Code},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use hmac::{Hmac, Mac};
use pm_verifier_contract::{
    protocol::{is_valid_identifier, Receipt, Request as Job},
    queue::{QueueError, QueueState, QueueStore, TrustPolicy},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::{sync::Semaphore, time::timeout};
use tower::ServiceExt;

struct Config {
    queue: QueueStore,
    host: [u8; 32],
    worker: [u8; 32],
    key: Vec<u8>,
    worker_id: String,
    cap: String,
    environment: String,
    slots: Arc<Semaphore>,
}
type App = Arc<Config>;
fn secret(name: &str) -> String {
    env::var(name)
        .ok()
        .filter(|s| s.len() >= 32 && s.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or_else(|| panic!("missing or invalid {name}"))
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
async fn auth(State(cfg): State<App>, req: Request, next: Next) -> Response {
    let expected = match req.uri().path() {
        "/v1/enqueue" | "/v1/status" => cfg.host,
        "/v1/claim" | "/v1/renew" | "/v1/complete" => cfg.worker,
        _ => return Code::NOT_FOUND.into_response(),
    };
    let mut headers = req.headers().get_all(header::AUTHORIZATION).iter();
    let Some(token) = headers
        .next()
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
    else {
        return Code::UNAUTHORIZED.into_response();
    };
    if headers.next().is_some() || !bool::from(Sha256::digest(token).as_slice().ct_eq(&expected)) {
        return Code::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

async fn work<F>(cfg: App, f: F) -> Result<Json<Value>, Code>
where
    F: FnOnce(&Config) -> Result<Value, QueueError> + Send + 'static,
{
    let permit = cfg
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| Code::TOO_MANY_REQUESTS)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f(&cfg)
    })
    .await
    .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
    .map(Json)
    .map_err(|_| Code::CONFLICT)
}
async fn enqueue(State(cfg): State<App>, Json(job): Json<Job>) -> Result<Json<Value>, Code> {
    if job.capability != cfg.cap || job.environment_id != cfg.environment {
        return Err(Code::UNPROCESSABLE_ENTITY);
    }
    work(cfg, move |c| {
        c.queue.transact(|q| Ok(json!(q.enqueue(job)?)))
    })
    .await
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    request_id: String,
}
async fn status(State(cfg): State<App>, Json(id): Json<Id>) -> Result<Json<Value>, Code> {
    work(cfg,move|c|c.queue.read(|q|{
        let view=q.status(&id.request_id)?;
        let signed=view.receipt.as_ref().map(|r|{
            let payload=json!(r).to_string();
            let mut mac=Hmac::<Sha256>::new_from_slice(&c.key).expect("HMAC key");
            mac.update(b"pm-verifier-v1\n");
            mac.update(payload.as_bytes());
            json!({"payload":payload,"mac":hex::encode(mac.finalize().into_bytes())})
        });
        Ok(json!({"state":view.state,"request":view.request,"attempts":view.attempts,"signed":signed}))
    })).await
}
async fn claim(State(cfg): State<App>) -> Result<Json<Value>, Code> {
    work(cfg, move |c| {
        c.queue.transact(|q: &mut QueueState| {
            let Some(lease) = q.claim(&c.worker_id, std::slice::from_ref(&c.cap), now(), 120)?
            else {
                return Ok(Value::Null);
            };
            let job = q.status(&lease.request_id)?.request;
            Ok(json!({"request":job,"lease":lease}))
        })
    })
    .await
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Renew {
    request_id: String,
    lease_id: String,
}
async fn renew(State(cfg): State<App>, Json(r): Json<Renew>) -> Result<Json<Value>, Code> {
    work(cfg, move |c| {
        c.queue.transact(|q| {
            Ok(json!(q.renew(
                &r.request_id,
                &r.lease_id,
                &c.worker_id,
                now(),
                120
            )?))
        })
    })
    .await
}
async fn complete(State(cfg): State<App>, Json(r): Json<Receipt>) -> Result<Json<Value>, Code> {
    if r.worker_id != cfg.worker_id
        || r.capability != cfg.cap
        || r.environment_id != cfg.environment
    {
        return Err(Code::FORBIDDEN);
    }
    work(cfg, move |c| {
        c.queue.transact(|q| {
            let policy = TrustPolicy::with_trusted_executor(&c.worker_id)?;
            Ok(json!(q.complete(r, &policy, now())?))
        })
    })
    .await
}
#[tokio::main]
async fn main() {
    let host = secret("PM_VERIFY_SUBMIT_TOKEN");
    let worker = secret("PM_VERIFY_WORKER_TOKEN");
    let key = secret("PM_VERIFY_RECEIPT_KEY");
    assert!(
        host != worker && host != key && worker != key,
        "distinct credentials required"
    );
    let dir = PathBuf::from(env::var_os("PM_VERIFY_STATE").expect("PM_VERIFY_STATE"));
    assert!(
        dir.is_absolute() && dir.is_dir(),
        "private queue directory required"
    );
    let field = |name: &str| {
        env::var(name)
            .ok()
            .filter(|s| is_valid_identifier(s))
            .unwrap_or_else(|| panic!("invalid {name}"))
    };
    let cfg = Arc::new(Config {
        queue: QueueStore::in_state_dir(&dir),
        host: Sha256::digest(host).into(),
        worker: Sha256::digest(worker).into(),
        key: key.into_bytes(),
        worker_id: field("PM_VERIFY_WORKER_ID"),
        cap: field("PM_VERIFY_CAPABILITY"),
        environment: field("PM_VERIFY_ENVIRONMENT"),
        slots: Arc::new(Semaphore::new(8)),
    });
    let router = Router::new()
        .route("/v1/enqueue", post(enqueue))
        .route("/v1/status", post(status))
        .route("/v1/claim", post(claim))
        .route("/v1/complete", post(complete))
        .route("/v1/renew", post(renew))
        .layer(DefaultBodyLimit::max(65536))
        .layer(middleware::from_fn_with_state(cfg.clone(), auth))
        .with_state(cfg);
    let addr: SocketAddr = env::var("PM_VERIFY_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8791".into())
        .parse()
        .expect("bind address");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    let slots = Arc::new(Semaphore::new(64));
    loop {
        let permit = slots.clone().acquire_owned().await.unwrap();
        let Ok((socket, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let app = router.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service = hyper::service::service_fn(move |req| app.clone().oneshot(req));
            let _ = timeout(
                Duration::from_secs(15),
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service),
            )
            .await;
        });
    }
}
