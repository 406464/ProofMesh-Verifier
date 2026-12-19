//! Offline Verifier queue and receipt state machine.
//!
//! This reference implementation only uses local files (one JSON document) and
//! logical time supplied by the caller. It never talks to ProofMesh, never
//! writes PM tasks/deliveries and never issues a passing verdict by itself:
//! only a configured trusted controlled executor may attach a non-`not_run`
//! outcome to a receipt.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::protocol::{
    identifier, ExecutionLease, Outcome, ProtocolError, Receipt, Request, SCHEMA_VERSION,
};

pub const QUEUE_SCHEMA_VERSION: u8 = 1;

/// Queue configuration. `trusted_executor` is the identity of the controlled
/// executor allowed to submit verdicts; `None` (the default) makes the queue
/// offline-only so every accepted receipt is `not_run`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QueueConfig {
    pub lease_ttl: i64,
    #[serde(default)]
    pub trusted_executor: Option<String>,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            lease_ttl: 30,
            trusted_executor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Leased,
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    pub request: Request,
    pub state: JobState,
    pub lease: Option<ExecutionLease>,
    pub attempts: u32,
    pub enqueued_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QueueFile {
    pub schema_version: u8,
    pub config: QueueConfig,
    pub jobs: BTreeMap<String, JobRecord>,
    pub receipts: BTreeMap<String, Receipt>,
}

impl QueueFile {
    fn new(config: QueueConfig) -> Self {
        Self {
            schema_version: QUEUE_SCHEMA_VERSION,
            config,
            jobs: BTreeMap::new(),
            receipts: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueError {
    Protocol(ProtocolError),
    InvalidWorker,
    RequestConflict { request_id: String },
    UnknownRequest { request_id: String },
    UnknownLease { lease_id: String },
    StaleLease { lease_id: String },
    LeaseExpired { lease_id: String },
    NotLeased { request_id: String },
    BindingConflict { field: &'static str },
    ReceiptConflict { request_id: String },
    UntrustedVerdict { issued_by: String },
    Storage { detail: String },
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(err) => write!(f, "{err}"),
            Self::InvalidWorker => write!(f, "worker_id is not a valid identifier"),
            Self::RequestConflict { request_id } => {
                write!(f, "request_id {request_id} already exists with different content")
            }
            Self::UnknownRequest { request_id } => write!(f, "unknown request {request_id}"),
            Self::UnknownLease { lease_id } => write!(f, "unknown execution lease {lease_id}"),
            Self::StaleLease { lease_id } => write!(f, "stale execution lease {lease_id}"),
            Self::LeaseExpired { lease_id } => write!(f, "execution lease {lease_id} expired"),
            Self::NotLeased { request_id } => write!(f, "request {request_id} is not leased"),
            Self::BindingConflict { field } => {
                write!(f, "receipt {field} does not match the original request")
            }
            Self::ReceiptConflict { request_id } => {
                write!(f, "request {request_id} already has a different receipt")
            }
            Self::UntrustedVerdict { issued_by } => write!(
                f,
                "executor {issued_by} is not a trusted controlled executor; offline receipts stay not_run"
            ),
            Self::Storage { detail } => write!(f, "queue storage error: {detail}"),
        }
    }
}

impl std::error::Error for QueueError {}

impl From<ProtocolError> for QueueError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

fn storage(detail: impl Into<String>) -> QueueError {
    QueueError::Storage {
        detail: detail.into(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum EnqueueOutcome {
    Enqueued { request_id: String },
    Duplicate { request_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub request: Request,
    pub lease: ExecutionLease,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum CompleteOutcome {
    Accepted { receipt: Receipt },
    Duplicate { receipt: Receipt },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QueryView {
    pub request_id: String,
    pub state: JobState,
    pub attempts: u32,
    pub lease: Option<ExecutionLease>,
    pub receipt: Option<Receipt>,
    pub request: Request,
}

/// File-backed (or in-memory) reference queue. Callers that share one queue
/// across threads wrap it in a `Mutex`; `claim` moves a job from `queued` to
/// `leased` exactly once so concurrent claims cannot hand out one job twice.
#[derive(Debug, Clone)]
pub struct VerifierQueue {
    file: QueueFile,
    path: Option<PathBuf>,
}

impl VerifierQueue {
    pub fn in_memory(config: QueueConfig) -> Self {
        Self {
            file: QueueFile::new(config),
            path: None,
        }
    }

    /// Opens `<dir>/queue.json` if present, otherwise starts an empty offline
    /// queue with the default config.
    pub fn open(dir: &Path) -> Result<Self, QueueError> {
        let path = dir.join("queue.json");
        if !path.exists() {
            return Ok(Self {
                file: QueueFile::new(QueueConfig::default()),
                path: Some(path),
            });
        }
        let text = fs::read_to_string(&path).map_err(|e| storage(e.to_string()))?;
        let file: QueueFile = serde_json::from_str(&text).map_err(|e| storage(e.to_string()))?;
        if file.schema_version != QUEUE_SCHEMA_VERSION {
            return Err(storage(format!(
                "unsupported queue schema_version {}",
                file.schema_version
            )));
        }
        Ok(Self {
            file,
            path: Some(path),
        })
    }

    pub fn config(&self) -> &QueueConfig {
        &self.file.config
    }

    pub fn set_config(&mut self, config: QueueConfig) {
        self.file.config = config;
    }

    /// Atomically writes the queue document (`queue.json.tmp` -> rename).
    pub fn save(&self) -> Result<(), QueueError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| storage(e.to_string()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_vec_pretty(&self.file).map_err(|e| storage(e.to_string()))?;
        fs::write(&tmp, body).map_err(|e| storage(e.to_string()))?;
        fs::rename(&tmp, path).map_err(|e| storage(e.to_string()))?;
        Ok(())
    }

    /// Registers a request. The same `request_id` with identical content is an
    /// idempotent duplicate; with different content it is a conflict.
    pub fn enqueue(&mut self, request: Request, now: i64) -> Result<EnqueueOutcome, QueueError> {
        request.validate()?;
        if let Some(job) = self.file.jobs.get(&request.request_id) {
            return if job.request == request {
                Ok(EnqueueOutcome::Duplicate {
                    request_id: request.request_id.clone(),
                })
            } else {
                Err(QueueError::RequestConflict {
                    request_id: request.request_id.clone(),
                })
            };
        }
        let request_id = request.request_id.clone();
        self.file.jobs.insert(
            request_id.clone(),
            JobRecord {
                request,
                state: JobState::Queued,
                lease: None,
                attempts: 0,
                enqueued_at: now,
                updated_at: now,
            },
        );
        Ok(EnqueueOutcome::Enqueued { request_id })
    }

    /// Requeues expired leases (timeout re-queue) and returns their ids.
    pub fn reap(&mut self, now: i64) -> Vec<String> {
        self.requeue_expired(now)
    }

    fn requeue_expired(&mut self, now: i64) -> Vec<String> {
        let mut requeued = Vec::new();
        for (id, job) in self.file.jobs.iter_mut() {
            if job.state == JobState::Leased
                && job
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.expires_at <= now)
            {
                job.state = JobState::Queued;
                job.lease = None;
                job.updated_at = now;
                requeued.push(id.clone());
            }
        }
        requeued
    }

    /// Leases the oldest queued request (by `enqueued_at`, then request id).
    /// A re-lease always increments the independent execution lease epoch.
    pub fn claim(&mut self, worker_id: &str, now: i64) -> Result<Option<Claim>, QueueError> {
        if !identifier(worker_id) {
            return Err(QueueError::InvalidWorker);
        }
        self.requeue_expired(now);
        let next_id = self
            .file
            .jobs
            .values()
            .filter(|job| job.state == JobState::Queued)
            .min_by(|a, b| {
                (a.enqueued_at, a.request.request_id.as_str())
                    .cmp(&(b.enqueued_at, b.request.request_id.as_str()))
            })
            .map(|job| job.request.request_id.clone());
        let Some(request_id) = next_id else {
            return Ok(None);
        };
        let ttl = self.file.config.lease_ttl;
        let job =
            self.file
                .jobs
                .get_mut(&request_id)
                .ok_or_else(|| QueueError::UnknownRequest {
                    request_id: request_id.clone(),
                })?;
        job.attempts = job.attempts.saturating_add(1);
        let epoch = u64::from(job.attempts);
        let lease = ExecutionLease {
            lease_id: format!("{request_id}:{worker_id}:{epoch}"),
            epoch,
            worker_id: worker_id.to_string(),
            request_id: request_id.clone(),
            attempt: job.attempts,
            expires_at: now + ttl,
        };
        job.state = JobState::Leased;
        job.lease = Some(lease.clone());
        job.updated_at = now;
        Ok(Some(Claim {
            request: job.request.clone(),
            lease,
        }))
    }

    /// Extends a live execution lease. A stale epoch/worker or expired lease
    /// is rejected; renewal never touches any user work lease.
    pub fn renew(
        &mut self,
        worker_id: &str,
        lease_id: &str,
        epoch: u64,
        now: i64,
    ) -> Result<ExecutionLease, QueueError> {
        if !identifier(worker_id) {
            return Err(QueueError::InvalidWorker);
        }
        let owner = self
            .file
            .jobs
            .iter()
            .find(|(_, job)| {
                job.lease
                    .as_ref()
                    .is_some_and(|lease| lease.lease_id == lease_id && lease.epoch == epoch)
            })
            .map(|(id, _)| id.clone())
            .ok_or_else(|| QueueError::UnknownLease {
                lease_id: lease_id.to_string(),
            })?;
        let ttl = self.file.config.lease_ttl;
        let job = self
            .file
            .jobs
            .get_mut(&owner)
            .ok_or_else(|| QueueError::UnknownLease {
                lease_id: lease_id.to_string(),
            })?;
        let Some(lease) = job.lease.as_mut() else {
            return Err(QueueError::UnknownLease {
                lease_id: lease_id.to_string(),
            });
        };
        if job.state != JobState::Leased || lease.worker_id != worker_id {
            return Err(QueueError::StaleLease {
                lease_id: lease_id.to_string(),
            });
        }
        if lease.expires_at <= now {
            return Err(QueueError::LeaseExpired {
                lease_id: lease_id.to_string(),
            });
        }
        lease.expires_at = now + ttl;
        job.updated_at = now;
        Ok(lease.clone())
    }

    /// Records a receipt for a leased request. Checks, in order: schema,
    /// lease owner/epoch, lease expiry, request bindings, trusted-executor
    /// gate, and receipt idempotency. Replaying the identical receipt returns
    /// `Duplicate`; a different receipt for the same request conflicts.
    pub fn complete(&mut self, receipt: &Receipt, now: i64) -> Result<CompleteOutcome, QueueError> {
        receipt.validate()?;
        let request_id = receipt.request_id.clone();
        let Some(job) = self.file.jobs.get(&request_id) else {
            return Err(QueueError::UnknownRequest { request_id });
        };
        if job.state == JobState::Completed {
            return match self.file.receipts.get(&request_id).cloned() {
                Some(existing) if existing == *receipt => {
                    Ok(CompleteOutcome::Duplicate { receipt: existing })
                }
                _ => Err(QueueError::ReceiptConflict { request_id }),
            };
        }
        let Some(lease) = job.lease.clone() else {
            return Err(QueueError::NotLeased { request_id });
        };
        if job.state != JobState::Leased {
            return Err(QueueError::NotLeased { request_id });
        }
        if receipt.lease_id != lease.lease_id
            || receipt.lease_epoch != lease.epoch
            || receipt.issued_by != lease.worker_id
        {
            return Err(QueueError::StaleLease {
                lease_id: receipt.lease_id.clone(),
            });
        }
        if lease.expires_at <= now {
            return Err(QueueError::LeaseExpired {
                lease_id: lease.lease_id.clone(),
            });
        }
        if let Some(field) = binding_conflict(&job.request, receipt) {
            return Err(QueueError::BindingConflict { field });
        }
        if receipt.outcome != Outcome::NotRun {
            let is_trusted = receipt.trusted
                && self.file.config.trusted_executor.as_deref() == Some(receipt.issued_by.as_str());
            if !is_trusted {
                return Err(QueueError::UntrustedVerdict {
                    issued_by: receipt.issued_by.clone(),
                });
            }
        }
        let Some(job) = self.file.jobs.get_mut(&request_id) else {
            return Err(QueueError::UnknownRequest { request_id });
        };
        job.state = JobState::Completed;
        job.updated_at = now;
        self.file.receipts.insert(request_id, receipt.clone());
        Ok(CompleteOutcome::Accepted {
            receipt: receipt.clone(),
        })
    }

    pub fn query(&self, request_id: &str) -> Result<QueryView, QueueError> {
        let job = self
            .file
            .jobs
            .get(request_id)
            .ok_or_else(|| QueueError::UnknownRequest {
                request_id: request_id.to_string(),
            })?;
        Ok(QueryView {
            request_id: request_id.to_string(),
            state: job.state,
            attempts: job.attempts,
            lease: job.lease.clone(),
            receipt: self.file.receipts.get(request_id).cloned(),
            request: job.request.clone(),
        })
    }

    /// Requests whose lease is still live or that completed with a receipt.
    pub fn pending_count(&self) -> usize {
        self.file
            .jobs
            .values()
            .filter(|job| job.state != JobState::Completed)
            .count()
    }

    pub fn receipt_count(&self) -> usize {
        self.file.receipts.len()
    }
}

fn binding_conflict(request: &Request, receipt: &Receipt) -> Option<&'static str> {
    if receipt.request_id != request.request_id {
        return Some("request_id");
    }
    if receipt.project_id != request.project_id {
        return Some("project_id");
    }
    if receipt.bench_id != request.bench_id {
        return Some("bench_id");
    }
    if receipt.manifest_version != request.manifest_version {
        return Some("manifest_version");
    }
    if receipt.work_id != request.work_id {
        return Some("work_id");
    }
    if receipt.work_version != request.work_version {
        return Some("work_version");
    }
    if receipt.delivery_id != request.delivery_id {
        return Some("delivery_id");
    }
    if receipt.capability != request.capability {
        return Some("capability");
    }
    if receipt.environment_id != request.environment_id {
        return Some("environment_id");
    }
    if receipt.content_sha256 != request.content_sha256 {
        return Some("content_sha256");
    }
    if receipt.schema_version != SCHEMA_VERSION {
        return Some("schema_version");
    }
    None
}
