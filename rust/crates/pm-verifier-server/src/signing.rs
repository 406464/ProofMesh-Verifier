//! Persistent once-on-completion HMAC-SHA256 receipt signing with key-ID metadata.
//!
//! Wire format remains 100% compatible with `ProofMesh` `verifier-shadow`:
//! `HMAC-SHA256(key, "pm-verifier-v1\n" || payload)` hex-encoded in `signed.mac`.
use hmac::{Hmac, Mac};
use pm_verifier_contract::{
    protocol::{is_valid_identifier, is_valid_sha256_hex, Receipt},
    queue::QueueError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub const SIGNING_DOMAIN: &[u8] = b"pm-verifier-v1\n";
const MAX_SIGNED_RECEIPT_BYTES: u64 = 65_536;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedReceipt {
    pub payload: String,
    pub mac: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
}

pub struct ReceiptSigner {
    dir: PathBuf,
    key: Vec<u8>,
    kid: Option<String>,
}

impl ReceiptSigner {
    pub fn new(state_dir: &Path, key: Vec<u8>, kid: Option<String>) -> Result<Self, &'static str> {
        Hmac::<Sha256>::new_from_slice(&key).map_err(|_| "invalid receipt HMAC key")?;
        if !kid.as_deref().is_none_or(is_valid_identifier) {
            return Err("invalid PM_VERIFY_RECEIPT_KEY_ID");
        }
        Ok(Self {
            dir: state_dir.join("signed_receipts"),
            key,
            kid,
        })
    }

    fn receipt_path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!(
            "{}.json",
            hex::encode(Sha256::digest(request_id.as_bytes()))
        ))
    }

    pub fn sign(&self, receipt: &Receipt) -> Result<SignedReceipt, QueueError> {
        let canonical = serde_json::to_value(receipt)
            .map_err(|e| QueueError::Io(format!("canonicalize receipt: {e}")))?;
        let payload = serde_json::to_string(&canonical)
            .map_err(|e| QueueError::Io(format!("serialize receipt: {e}")))?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key)
            .map_err(|_| QueueError::Io("invalid HMAC key".into()))?;
        mac.update(SIGNING_DOMAIN);
        mac.update(payload.as_bytes());
        Ok(SignedReceipt {
            payload,
            mac: hex::encode(mac.finalize().into_bytes()),
            kid: self.kid.clone(),
        })
    }

    pub fn store_overwrite(
        &self,
        request_id: &str,
        signed: &SignedReceipt,
    ) -> Result<(), QueueError> {
        let mut bytes = serde_json::to_vec(signed)
            .map_err(|e| QueueError::Io(format!("serialize signed receipt: {e}")))?;
        bytes.push(b'\n');
        atomic_write_bytes(&self.receipt_path(request_id), &bytes)
    }

    pub fn load(
        &self,
        request_id: &str,
        expected: &Receipt,
    ) -> Result<Option<SignedReceipt>, QueueError> {
        let path = self.receipt_path(request_id);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(QueueError::Io(format!("stat signed receipt: {err}"))),
        };
        if !meta.file_type().is_file() {
            return Err(QueueError::CorruptState(
                "signed receipt entry is not a regular file".into(),
            ));
        }
        if meta.len() > MAX_SIGNED_RECEIPT_BYTES {
            return Err(QueueError::CorruptState(
                "signed receipt exceeds size limit".into(),
            ));
        }
        let file = fs::File::open(&path)
            .map_err(|e| QueueError::Io(format!("open signed receipt: {e}")))?;
        let mut raw = Vec::new();
        file.take(MAX_SIGNED_RECEIPT_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|e| QueueError::Io(format!("read signed receipt: {e}")))?;
        if raw.len() as u64 > MAX_SIGNED_RECEIPT_BYTES {
            return Err(QueueError::CorruptState(
                "signed receipt exceeded size limit while reading".into(),
            ));
        }
        let signed: SignedReceipt = serde_json::from_slice(&raw)
            .map_err(|e| QueueError::CorruptState(format!("parse signed receipt: {e}")))?;
        if !is_valid_sha256_hex(&signed.mac) {
            return Err(QueueError::CorruptState(
                "signed receipt has invalid mac digest".into(),
            ));
        }
        if !signed.kid.as_deref().is_none_or(is_valid_identifier) {
            return Err(QueueError::CorruptState(
                "signed receipt has invalid kid".into(),
            ));
        }
        let parsed: Receipt = serde_json::from_str(&signed.payload)
            .map_err(|e| QueueError::CorruptState(format!("parse signed receipt payload: {e}")))?;
        if &parsed != expected {
            return Err(QueueError::CorruptState(
                "signed receipt payload diverges from queue receipt".into(),
            ));
        }
        Ok(Some(signed))
    }
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), QueueError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)
            .map_err(|e| QueueError::Io(format!("create signed_receipts dir: {e}")))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| QueueError::Io("signed receipt path has no file name".into()))?;
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (temp_path, mut file) = loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = path.with_file_name(format!(".{file_name}.tmp-{pid}-{nanos}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(QueueError::Io(format!(
                    "create signed receipt temp file: {err}"
                )));
            }
        }
    };

    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(QueueError::Io(format!("write/sync signed receipt: {err}")));
    }
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(QueueError::Io(format!("rename signed receipt: {err}")));
    }
    #[cfg(unix)]
    {
        if let Ok(dir) = fs::File::open(parent.unwrap_or_else(|| Path::new("."))) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}
