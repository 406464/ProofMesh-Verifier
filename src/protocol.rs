//! Versioned request / receipt protocol for the offline Verifier contract.
//!
//! The request binds one workbench work item and one delivery content digest.
//! Execution leases are owned by the verifier queue and are completely
//! separate from the user's work lease held by ProofMesh.

use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u8 = 1;

/// Identifier rule shared with the workbench contract (1..=128 ASCII letters,
/// digits or `-_:.`).
pub fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

pub fn lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    SchemaVersion(u8),
    InvalidIdentifier(&'static str),
    InvalidDigest,
    ZeroWorkVersion,
    FailureClassMismatch,
    UntrustedVerdict,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SchemaVersion(version) => write!(f, "unsupported schema_version {version}"),
            Self::InvalidIdentifier(field) => write!(f, "invalid identifier in {field}"),
            Self::InvalidDigest => write!(f, "content_sha256 must be 64 lowercase hex characters"),
            Self::ZeroWorkVersion => write!(f, "work_version must be positive"),
            Self::FailureClassMismatch => write!(
                f,
                "failure_class does not match outcome (failed=proof_rejected, \
                 infra_fault=resource_limit|environment|timeout, passed/not_run=none)"
            ),
            Self::UntrustedVerdict => write!(
                f,
                "only a trusted controlled executor may issue a non-not_run receipt"
            ),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// One verification request. Field set is fixed (schema v1); unknown fields
/// are rejected and the request itself never carries a verdict.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub schema_version: u8,
    pub request_id: String,
    pub project_id: String,
    pub bench_id: String,
    pub manifest_version: String,
    pub work_id: String,
    pub work_version: u64,
    pub delivery_id: String,
    pub capability: String,
    pub environment_id: String,
    pub content_sha256: String,
}

impl Request {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::SchemaVersion(self.schema_version));
        }
        if self.work_version == 0 {
            return Err(ProtocolError::ZeroWorkVersion);
        }
        for (name, value) in [
            ("request_id", &self.request_id),
            ("project_id", &self.project_id),
            ("bench_id", &self.bench_id),
            ("manifest_version", &self.manifest_version),
            ("work_id", &self.work_id),
            ("delivery_id", &self.delivery_id),
            ("capability", &self.capability),
            ("environment_id", &self.environment_id),
        ] {
            if !identifier(value) {
                return Err(ProtocolError::InvalidIdentifier(name));
            }
        }
        if !lowercase_sha256(&self.content_sha256) {
            return Err(ProtocolError::InvalidDigest);
        }
        Ok(())
    }
}

/// What the verifier learned. Offline previews and offline queues can only
/// produce `NotRun`; the other values require a trusted controlled executor.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    NotRun,
    Failed,
    Passed,
    InfraFault,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    ProofRejected,
    ResourceLimit,
    Environment,
    Timeout,
}

/// Execution lease issued by the Verifier queue. It is independent of any
/// user work lease: no ProofMesh lease token or epoch is referenced.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExecutionLease {
    pub lease_id: String,
    pub epoch: u64,
    pub worker_id: String,
    pub request_id: String,
    pub attempt: u32,
    pub expires_at: i64,
}

/// Verification receipt bound to the request bindings, one execution lease
/// and one outcome. `trusted` is only ever set by a controlled executor.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema_version: u8,
    pub request_id: String,
    pub project_id: String,
    pub bench_id: String,
    pub manifest_version: String,
    pub work_id: String,
    pub work_version: u64,
    pub delivery_id: String,
    pub capability: String,
    pub environment_id: String,
    pub content_sha256: String,
    pub lease_id: String,
    pub lease_epoch: u64,
    pub issued_by: String,
    pub outcome: Outcome,
    #[serde(default)]
    pub failure_class: Option<FailureClass>,
    #[serde(default)]
    pub trusted: bool,
}

impl Receipt {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ProtocolError::SchemaVersion(self.schema_version));
        }
        if self.work_version == 0 {
            return Err(ProtocolError::ZeroWorkVersion);
        }
        for (name, value) in [
            ("request_id", &self.request_id),
            ("project_id", &self.project_id),
            ("bench_id", &self.bench_id),
            ("manifest_version", &self.manifest_version),
            ("work_id", &self.work_id),
            ("delivery_id", &self.delivery_id),
            ("capability", &self.capability),
            ("environment_id", &self.environment_id),
            ("lease_id", &self.lease_id),
            ("issued_by", &self.issued_by),
        ] {
            if !identifier(value) {
                return Err(ProtocolError::InvalidIdentifier(name));
            }
        }
        if !lowercase_sha256(&self.content_sha256) {
            return Err(ProtocolError::InvalidDigest);
        }
        let class_ok = match self.outcome {
            Outcome::NotRun | Outcome::Passed => self.failure_class.is_none(),
            Outcome::Failed => self.failure_class == Some(FailureClass::ProofRejected),
            Outcome::InfraFault => matches!(
                self.failure_class,
                Some(
                    FailureClass::ResourceLimit | FailureClass::Environment | FailureClass::Timeout
                )
            ),
        };
        if !class_ok {
            return Err(ProtocolError::FailureClassMismatch);
        }
        if self.outcome != Outcome::NotRun && !self.trusted {
            // An untrusted receipt can never carry a verdict.
            return Err(ProtocolError::UntrustedVerdict);
        }
        Ok(())
    }
}
