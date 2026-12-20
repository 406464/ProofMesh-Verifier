//! Minimal std-only HTTP service face for the standalone verification queue.
//!
//! The service reuses the same [`QueueStore`], protocol types, cross-process
//! file lock and process-local [`TrustPolicy`] as the CLI. It never persists
//! trust configuration, never talks to ProofMesh, and keeps offline mode as
//! the default (offline receipts may only be `not_run`).
//!
//! API (all bodies are JSON, `schema_version` 1):
//! * `GET  /healthz`
//! * `POST /v1/jobs`           enqueue a [`Request`]
//! * `POST /v1/claims`         claim the oldest queued job
//! * `POST /v1/leases/renew`   renew an active execution lease
//! * `POST /v1/receipts`       settle or requeue a leased job with a [`Receipt`]
//! * `POST /v1/reap`           requeue or exhaust expired leases
//! * `GET  /v1/jobs/{id}`      read job status, active lease, history and receipt

use crate::protocol::{is_valid_identifier, Receipt, Request, MAX_PREVIEW_BYTES, SCHEMA_VERSION};
use crate::queue::{
    CompleteResult, EnqueueResult, QueueError, QueueState, QueueStore, ReapSummary, TrustPolicy,
};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Maximum bytes accepted for the request line plus all headers.
pub const MAX_HEADER_BYTES: usize = 8_192;
/// Maximum request body bytes, aligned with the protocol preview limit.
pub const MAX_BODY_BYTES: usize = MAX_PREVIEW_BYTES;
/// Maximum request target length.
pub const MAX_PATH_BYTES: usize = 1_024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_POLL: Duration = Duration::from_millis(10);
const MAX_CONNECTIONS: usize = 64;
const TRUSTED_HEADER: &str = "x-verifier-now";

/// Clock source used for lease expiry and monotonic queue timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockMode {
    /// Unix wall-clock seconds, clamped to the queue's monotonic watermark.
    Wall,
    /// Deterministic logic clock starting at `start`, advancing by one per
    /// mutating request.
    Logical { start: u64 },
}

/// Process-local service configuration. Nothing in here is written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Optional `max_attempts` for a fresh queue; must match an existing queue.
    pub max_attempts: Option<u32>,
    /// Controlled executor identity allowed to issue authoritative verdicts.
    /// `None` keeps the service offline-only.
    pub trusted_executor: Option<String>,
    /// Clock source; defaults to [`ClockMode::Wall`].
    pub clock: ClockMode,
    /// Whether the `X-Verifier-Now` header is honoured (required for
    /// deterministic replay tests; disabled by default).
    pub allow_client_clock: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_attempts: None,
            trusted_executor: None,
            clock: ClockMode::Wall,
            allow_client_clock: false,
        }
    }
}

/// Error mapped onto an HTTP error response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn bad_http(message: impl Into<String>) -> Self {
        Self::new(400, "invalid_http", message)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<QueueError> for ApiError {
    fn from(err: QueueError) -> Self {
        let message = err.to_string();
        match err {
            QueueError::Protocol(_)
            | QueueError::InvalidTtl
            | QueueError::InvalidMaxAttempts(_)
            | QueueError::MaxAttemptsMismatch { .. } => Self::new(400, "invalid_request", message),
            QueueError::TimeOverflow | QueueError::CounterOverflow(_) => {
                Self::new(500, "counter_overflow", message)
            }
            QueueError::ClockRollback { .. } => Self::new(409, "clock_rollback", message),
            QueueError::CapacityExceeded(_) => Self::new(429, "capacity_exceeded", message),
            QueueError::RequestConflict(_) => Self::new(409, "request_conflict", message),
            QueueError::UnknownJob(_) => Self::new(404, "unknown_job", message),
            QueueError::BindingMismatch(_) => Self::new(409, "binding_mismatch", message),
            QueueError::StaleLease(_) => Self::new(409, "stale_lease", message),
            QueueError::ReceiptConflict(_) => Self::new(409, "receipt_conflict", message),
            QueueError::UntrustedVerdict(_) => Self::new(403, "untrusted_verdict", message),
            QueueError::CorruptState(_) | QueueError::Io(_) => {
                Self::new(500, "queue_storage_error", message)
            }
            QueueError::LockTimeout(_) => Self::new(503, "queue_lock_timeout", message),
        }
    }
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn ok(value: &Value) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Self { status: 200, body },
            Err(err) => Self {
                status: 500,
                body: error_body(&ApiError::new(
                    500,
                    "serialization_error",
                    format!("serialize response failed: {err}"),
                )),
            },
        }
    }

    fn error(err: &ApiError) -> Self {
        Self {
            status: err.status,
            body: error_body(err),
        }
    }
}

fn error_body(err: &ApiError) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "error": err.message,
        "code": err.code,
        "schema_version": SCHEMA_VERSION,
    }))
    .unwrap_or_else(|_| {
        b"{\"error\":\"serialization failed\",\"code\":\"serialization_error\"}".to_vec()
    })
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn write_response(stream: &mut TcpStream, response: &HttpResponse) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.status,
        reason_phrase(response.status),
        response.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    remaining: &mut usize,
) -> Result<Option<String>, ApiError> {
    let mut buf = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .map_err(|err| ApiError::new(400, "http_read_error", err.to_string()))?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(ApiError::bad_http(
                "connection closed before end of HTTP line",
            ));
        }
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(index) => (index + 1, true),
            None => (available.len(), false),
        };
        if buf.len() + take > *remaining {
            return Err(ApiError::new(
                413,
                "headers_too_large",
                format!("HTTP request headers exceed {MAX_HEADER_BYTES} bytes"),
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if done {
            break;
        }
    }
    *remaining -= buf.len();
    let line = String::from_utf8(buf)
        .map_err(|_| ApiError::bad_http("HTTP request is not valid UTF-8"))?;
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

fn read_request<R: BufRead>(reader: &mut R) -> Result<Option<HttpRequest>, ApiError> {
    let mut remaining = MAX_HEADER_BYTES;
    let Some(first) = read_line_bounded(reader, &mut remaining)? else {
        return Ok(None);
    };
    let parts: Vec<&str> = first.split(' ').collect();
    if parts.len() != 3 {
        return Err(ApiError::bad_http("malformed HTTP request line"));
    }
    let (method, path, version) = (parts[0], parts[1], parts[2]);
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(ApiError::new(
            400,
            "unsupported_http_version",
            format!("unsupported HTTP version '{version}'"),
        ));
    }
    if method.is_empty() || path.is_empty() || !path.starts_with('/') {
        return Err(ApiError::bad_http("malformed HTTP request target"));
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(ApiError::bad_http("request target too long"));
    }
    let method = method.to_ascii_uppercase();
    let mut headers = BTreeMap::new();
    loop {
        let Some(line) = read_line_bounded(reader, &mut remaining)? else {
            return Err(ApiError::bad_http(
                "connection closed before end of HTTP headers",
            ));
        };
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ApiError::bad_http("malformed HTTP header"));
        };
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty()
            || name
                .bytes()
                .any(|b| !(0x21..=0x7e).contains(&b) || b == b'(' || b == b')')
        {
            return Err(ApiError::bad_http("invalid HTTP header name"));
        }
        let value = value.trim().to_string();
        if let Some(existing) = headers.get(&name) {
            if existing != &value {
                return Err(ApiError::bad_http("conflicting duplicate HTTP header"));
            }
        } else {
            headers.insert(name, value);
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(ApiError::new(
            400,
            "transfer_encoding_unsupported",
            "Transfer-Encoding is not supported; send Content-Length",
        ));
    }
    let content_length = match headers.get("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| ApiError::bad_http("invalid Content-Length"))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(ApiError::new(
            413,
            "body_too_large",
            format!("request body exceeds {MAX_BODY_BYTES} bytes"),
        ));
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| ApiError::bad_http("truncated HTTP request body"))?;
    }
    Ok(Some(HttpRequest {
        method,
        path: path.to_string(),
        headers,
        body,
    }))
}

fn parse_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body)
        .map_err(|err| ApiError::new(400, "invalid_json", format!("invalid JSON body: {err}")))
}

fn client_now(req: &HttpRequest, config: &ServerConfig) -> Result<Option<u64>, ApiError> {
    let Some(raw) = req.header(TRUSTED_HEADER) else {
        return Ok(None);
    };
    if !config.allow_client_clock {
        return Err(ApiError::new(
            400,
            "client_clock_disabled",
            "X-Verifier-Now requires the service flag --allow-client-clock",
        ));
    }
    raw.parse::<u64>().map(Some).map_err(|_| {
        ApiError::new(
            400,
            "invalid_clock",
            "X-Verifier-Now must be an unsigned integer",
        )
    })
}

fn clock_for_state(
    state: &QueueState,
    config: &ServerConfig,
    supplied: Option<u64>,
) -> Result<u64, QueueError> {
    if let Some(now) = supplied {
        return Ok(now);
    }
    match config.clock {
        ClockMode::Logical { start } => {
            if state.last_clock < start {
                Ok(start)
            } else {
                state
                    .last_clock
                    .checked_add(1)
                    .ok_or(QueueError::CounterOverflow("logical_clock"))
            }
        }
        ClockMode::Wall => {
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            Ok(wall.max(state.last_clock))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    worker_id: String,
    ttl: u64,
    #[serde(default)]
    capabilities: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewBody {
    request_id: String,
    lease_id: String,
    worker_id: String,
    ttl: u64,
}

enum Route<'a> {
    Health,
    Jobs,
    Job(&'a str),
    Claims,
    Renew,
    Receipts,
    Reap,
}

fn route_of(path: &str) -> Option<(Route<'_>, &'static str)> {
    match path {
        "/healthz" => Some((Route::Health, "GET")),
        "/v1/jobs" => Some((Route::Jobs, "POST")),
        "/v1/claims" => Some((Route::Claims, "POST")),
        "/v1/leases/renew" => Some((Route::Renew, "POST")),
        "/v1/receipts" => Some((Route::Receipts, "POST")),
        "/v1/reap" => Some((Route::Reap, "POST")),
        _ => path
            .strip_prefix("/v1/jobs/")
            .map(|id| (Route::Job(id), "GET")),
    }
}

fn dispatch(
    store: &QueueStore,
    policy: &TrustPolicy,
    config: &ServerConfig,
    req: &HttpRequest,
) -> Result<Value, ApiError> {
    if req.path.contains('?') || req.path.contains('#') {
        return Err(ApiError::new(
            400,
            "query_not_supported",
            "query strings and fragments are not supported",
        ));
    }
    let Some((route, expected_method)) = route_of(&req.path) else {
        return Err(ApiError::new(404, "not_found", "unknown path"));
    };
    if req.method != expected_method {
        return Err(ApiError::new(
            405,
            "method_not_allowed",
            format!("{} {} is not allowed", req.method, req.path),
        ));
    }
    let supplied_now = client_now(req, config)?;

    match route {
        Route::Health => Ok(json!({
            "status": "ok",
            "schema_version": SCHEMA_VERSION,
            "mode": if config.trusted_executor.is_some() { "controlled" } else { "offline_only" },
            "clock": match config.clock {
                ClockMode::Wall => "wall",
                ClockMode::Logical { .. } => "logical",
            },
        })),
        Route::Jobs => {
            let request: Request = parse_json(&req.body)?;
            let outcome: EnqueueResult = store.transact(|state| state.enqueue(request))?;
            serde_json::to_value(outcome)
                .map_err(|err| ApiError::new(500, "serialization_error", err.to_string()))
        }
        Route::Job(id) => {
            if !is_valid_identifier(id) {
                return Err(ApiError::new(
                    400,
                    "invalid_request_id",
                    "invalid request_id",
                ));
            }
            let view = store.read(|state| state.status(id))?;
            serde_json::to_value(view)
                .map_err(|err| ApiError::new(500, "serialization_error", err.to_string()))
        }
        Route::Claims => {
            let body: ClaimBody = parse_json(&req.body)?;
            let lease = store.transact(|state| {
                let now = clock_for_state(state, config, supplied_now)?;
                state.claim(&body.worker_id, &body.capabilities, now, body.ttl)
            })?;
            match lease {
                Some(lease) => serde_json::to_value(json!({"status": "claimed", "lease": lease}))
                    .map_err(|err| ApiError::new(500, "serialization_error", err.to_string())),
                None => Ok(json!({"status": "empty", "lease": null})),
            }
        }
        Route::Renew => {
            let body: RenewBody = parse_json(&req.body)?;
            let lease = store.transact(|state| {
                let now = clock_for_state(state, config, supplied_now)?;
                state.renew(
                    &body.request_id,
                    &body.lease_id,
                    &body.worker_id,
                    now,
                    body.ttl,
                )
            })?;
            serde_json::to_value(json!({"status": "renewed", "lease": lease}))
                .map_err(|err| ApiError::new(500, "serialization_error", err.to_string()))
        }
        Route::Receipts => {
            let receipt: Receipt = parse_json(&req.body)?;
            let outcome: CompleteResult = store.transact(|state| {
                let now = clock_for_state(state, config, supplied_now)?;
                state.complete(receipt, policy, now)
            })?;
            serde_json::to_value(outcome)
                .map_err(|err| ApiError::new(500, "serialization_error", err.to_string()))
        }
        Route::Reap => {
            let summary: ReapSummary = store.transact(|state| {
                let now = clock_for_state(state, config, supplied_now)?;
                state.reap_expired(now)
            })?;
            serde_json::to_value(summary)
                .map_err(|err| ApiError::new(500, "serialization_error", err.to_string()))
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    store: &QueueStore,
    policy: &TrustPolicy,
    config: &ServerConfig,
) {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let response = match read_request(&mut reader) {
        Ok(Some(req)) => match dispatch(store, policy, config, &req) {
            Ok(value) => HttpResponse::ok(&value),
            Err(err) => HttpResponse::error(&err),
        },
        Ok(None) => return,
        Err(err) => HttpResponse::error(&err),
    };
    let _ = write_response(&mut stream, &response);
}

fn reap_finished(connections: &Mutex<Vec<JoinHandle<()>>>) {
    let Ok(mut guards) = connections.lock() else {
        return;
    };
    let mut alive = Vec::with_capacity(guards.len());
    for handle in guards.drain(..) {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            alive.push(handle);
        }
    }
    *guards = alive;
}

/// Handle for an in-process HTTP service bound to a live listener.
pub struct ServerHandle {
    /// Actually bound socket address (`127.0.0.1:0` resolves to the real port).
    pub addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ServerHandle {
    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if let Ok(mut guards) = self.connections.lock() {
            for handle in guards.drain(..) {
                let _ = handle.join();
            }
        }
    }

    /// Signal the accept loop to stop and wait for in-flight connections.
    pub fn shutdown(mut self) {
        self.stop();
    }

    /// Block until the accept loop exits (or a shutdown signal is delivered).
    pub fn wait(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_store(state_dir: &Path, config: &ServerConfig) -> Result<QueueStore, ApiError> {
    let store = match config.max_attempts {
        Some(limit) => QueueStore::with_max_attempts(state_dir, limit)?,
        None => QueueStore::in_state_dir(state_dir),
    };
    // Fail fast on corrupt state or a max_attempts mismatch with existing data.
    store.read(|_| Ok(()))?;
    Ok(store)
}

/// Start the HTTP service on an already-bound listener in a background thread.
///
/// The listener is switched to non-blocking mode. Each connection is handled
/// on its own thread; queue mutations are serialized by `QueueStore`'s
/// cross-process lock and atomic persistence.
pub fn spawn(
    listener: TcpListener,
    state_dir: PathBuf,
    config: ServerConfig,
) -> Result<ServerHandle, ApiError> {
    let store = build_store(&state_dir, &config)?;
    let policy = match &config.trusted_executor {
        Some(worker) => TrustPolicy::with_trusted_executor(worker)?,
        None => TrustPolicy::offline_only(),
    };
    let addr = listener
        .local_addr()
        .map_err(|err| ApiError::new(500, "bind_error", format!("local_addr failed: {err}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| ApiError::new(500, "bind_error", format!("nonblocking failed: {err}")))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = shutdown.clone();
    let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let connections_loop = connections.clone();
    let store = Arc::new(store);
    let policy = Arc::new(policy);
    let config = Arc::new(config);

    let join = thread::spawn(move || {
        while !shutdown_loop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    reap_finished(&connections_loop);
                    let saturated = connections_loop
                        .lock()
                        .is_ok_and(|guards| guards.len() >= MAX_CONNECTIONS);
                    if saturated {
                        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
                        let response = HttpResponse::error(&ApiError::new(
                            503,
                            "server_busy",
                            format!("more than {MAX_CONNECTIONS} concurrent connections"),
                        ));
                        let _ = write_response(&mut stream, &response);
                        continue;
                    }
                    let store = store.clone();
                    let policy = policy.clone();
                    let config = config.clone();
                    let handle = thread::spawn(move || {
                        handle_connection(stream, &store, &policy, &config);
                    });
                    if let Ok(mut guards) = connections_loop.lock() {
                        guards.push(handle);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(ACCEPT_POLL);
                }
                Err(_) => thread::sleep(ACCEPT_POLL),
            }
        }
    });

    Ok(ServerHandle {
        addr,
        shutdown,
        join: Some(join),
        connections,
    })
}

/// Blocking variant of [`spawn`] used by the `serve` CLI subcommand.
pub fn run(
    listener: TcpListener,
    state_dir: PathBuf,
    config: ServerConfig,
) -> Result<(), ApiError> {
    let mut handle = spawn(listener, state_dir, config)?;
    if let Some(join) = handle.join.take() {
        let _ = join.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(raw: &[u8]) -> Result<Option<HttpRequest>, ApiError> {
        let mut reader = BufReader::new(Cursor::new(raw.to_vec()));
        read_request(&mut reader)
    }

    #[test]
    fn parser_rejects_oversized_headers_and_truncated_body() {
        let huge = format!(
            "GET /healthz HTTP/1.1\r\nX-Big: {}\r\n\r\n",
            "a".repeat(MAX_HEADER_BYTES)
        );
        let err = parse(huge.as_bytes()).unwrap_err();
        assert_eq!(err.status, 413);
        assert_eq!(err.code, "headers_too_large");

        let truncated = "POST /v1/jobs HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc";
        let err = parse(truncated.as_bytes()).unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "invalid_http");

        let valid = "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
        let req = parse(valid.as_bytes()).unwrap().unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/healthz");
        assert!(parse(b"").unwrap().is_none());
    }
}
