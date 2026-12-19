use pm_verifier_contract::preview;
use serde_json::{json, Value};

const LEAN: &[u8] = include_bytes!("../examples/lean4-proof.json");

#[test]
fn preserves_bindings_without_issuing_a_verdict() {
    for input in [LEAN, include_bytes!("../examples/parity-725.json")] {
        let res = preview(input).unwrap();
        assert_eq!(
            res["request"],
            serde_json::from_slice::<Value>(input).unwrap()
        );
        assert_eq!(res["execution"], "not_run");
        assert_eq!(res["verdict"], Value::Null);
    }
}

#[test]
fn rejects_malformed_or_privileged_input() {
    for (field, bad) in [
        ("schema_version", json!(2)),
        ("work_version", json!(0)),
        ("request_id", json!("")),
        ("content_sha256", json!("A".repeat(64))),
        ("environment_id", json!(null)),
        ("verdict", json!("pass")),
    ] {
        let mut req: Value = serde_json::from_slice(LEAN).unwrap();
        req[field] = bad;
        assert!(
            preview(&serde_json::to_vec(&req).unwrap()).is_none(),
            "{field}"
        );
    }
}
