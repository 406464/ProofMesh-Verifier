//! Offline envelope validation only. No jobs, network, or authoritative verdicts.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema_version: u8,
    request_id: String,
    project_id: String,
    bench_id: String,
    manifest_version: String,
    work_id: String,
    work_version: u64,
    delivery_id: String,
    capability: String,
    environment_id: String,
    content_sha256: String,
}

fn identifier(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

pub fn preview(bytes: &[u8]) -> Option<Value> {
    let req: Request = serde_json::from_slice(bytes).ok()?;
    if req.schema_version != 1
        || req.work_version == 0
        || ![
            &req.request_id,
            &req.project_id,
            &req.bench_id,
            &req.manifest_version,
            &req.work_id,
            &req.delivery_id,
            &req.capability,
            &req.environment_id,
        ]
        .iter()
        .all(|id| identifier(id))
        || req.content_sha256.len() != 64
        || !req
            .content_sha256
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return None;
    }
    Some(json!({"request": req, "mode":"offline", "execution":"not_run", "verdict":null}))
}
