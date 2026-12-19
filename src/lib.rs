//! Offline Verifier contract: versioned requests, leases, receipts and an
//! offline queue state machine. No jobs run, no network is used and no
//! authoritative verdict is issued here.

pub mod protocol;
pub mod queue;

pub use protocol::{
    ExecutionLease, FailureClass, Outcome, ProtocolError, Receipt, Request, SCHEMA_VERSION,
};
pub use queue::{
    Claim, CompleteOutcome, EnqueueOutcome, JobRecord, JobState, QueryView, QueueConfig,
    QueueError, VerifierQueue, QUEUE_SCHEMA_VERSION,
};

use serde_json::{json, Value};

/// Offline preview of a workbench request (kept from the initial contract).
/// Valid requests always echo the request with `execution: "not_run"` and a
/// null verdict; malformed or privileged fields return `None`.
pub fn preview(bytes: &[u8]) -> Option<Value> {
    let req: Request = serde_json::from_slice(bytes).ok()?;
    req.validate().ok()?;
    Some(json!({"request": req, "mode":"offline", "execution":"not_run", "verdict":null}))
}
