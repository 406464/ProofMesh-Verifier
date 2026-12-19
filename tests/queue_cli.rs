use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn run(args: &[&str], stdin: Option<&[u8]>) -> (i32, Value) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pm-verifier-contract"));
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = command.spawn().expect("spawn binary");
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: Value =
        serde_json::from_str(stdout.trim()).unwrap_or_else(|_| json!({"raw": stdout}));
    (output.status.code().unwrap_or(-1), parsed)
}

fn request(id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "schema_version": 1,
        "request_id": id,
        "project_id": "demo",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "work_id": "work-lean4-proof",
        "work_version": 1,
        "delivery_id": "delivery-lean4-proof",
        "capability": "lean4:l1",
        "environment_id": "fixture-v1",
        "content_sha256": "5d662fe352e21e04c5597d608de7350a8ebfa1df9f52a397cc70d04c8daa10d6"
    }))
    .unwrap()
}

fn receipt_from_claim(
    claim: &Value,
    outcome: &str,
    failure_class: Option<&str>,
    trusted: bool,
) -> Vec<u8> {
    let request = &claim["request"];
    let mut receipt = json!({
        "schema_version": 1,
        "request_id": request["request_id"],
        "project_id": request["project_id"],
        "bench_id": request["bench_id"],
        "manifest_version": request["manifest_version"],
        "work_id": request["work_id"],
        "work_version": request["work_version"],
        "delivery_id": request["delivery_id"],
        "capability": request["capability"],
        "environment_id": request["environment_id"],
        "content_sha256": request["content_sha256"],
        "lease_id": claim["lease"]["lease_id"],
        "lease_epoch": claim["lease"]["epoch"],
        "issued_by": claim["lease"]["worker_id"],
        "outcome": outcome,
        "trusted": trusted
    });
    if let Some(class) = failure_class {
        receipt["failure_class"] = json!(class);
    }
    serde_json::to_vec(&receipt).unwrap()
}

#[test]
fn offline_queue_cli_roundtrip_then_controlled_verdict() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("pm_verifier_cli_{}_{nanos}", std::process::id()));
    let dir = dir.to_string_lossy().to_string();

    // Default mode (no subcommand) keeps the offline preview contract.
    let (code, preview) = run(&[], Some(&request("r-preview")));
    assert_eq!(code, 0);
    assert_eq!(preview["execution"], "not_run");
    assert_eq!(preview["verdict"], Value::Null);

    // enqueue -> duplicate enqueue -> claim -> query
    let (code, enqueued) = run(
        &["enqueue", "--state-dir", &dir, "--now", "100"],
        Some(&request("r1")),
    );
    assert_eq!(code, 0);
    assert_eq!(enqueued["result"], "enqueued");
    let (code, duplicate) = run(
        &["enqueue", "--state-dir", &dir, "--now", "101"],
        Some(&request("r1")),
    );
    assert_eq!(code, 0);
    assert_eq!(duplicate["result"], "duplicate");
    let (code, claim) = run(
        &[
            "claim",
            "--state-dir",
            &dir,
            "--now",
            "100",
            "--worker",
            "w1",
        ],
        None,
    );
    assert_eq!(code, 0, "{claim}");
    assert_eq!(claim["lease"]["epoch"], 1);
    assert_eq!(claim["lease"]["lease_id"], "r1:w1:1");
    let (code, view) = run(&["query", "--state-dir", &dir, "--request-id", "r1"], None);
    assert_eq!(code, 0);
    assert_eq!(view["state"], "leased");

    // untrusted pass is refused; offline receipt stays not_run
    let pass = receipt_from_claim(&claim, "passed", None, true);
    let (code, refused) = run(
        &["complete", "--state-dir", &dir, "--now", "110"],
        Some(&pass),
    );
    assert_eq!(code, 1, "{refused}");
    assert!(refused["error"]
        .as_str()
        .unwrap()
        .contains("not a trusted controlled executor"));
    let not_run = receipt_from_claim(&claim, "not_run", None, false);
    let (code, accepted) = run(
        &["complete", "--state-dir", &dir, "--now", "110"],
        Some(&not_run),
    );
    assert_eq!(code, 0, "{accepted}");
    assert_eq!(accepted["result"], "accepted");
    let (_, view) = run(&["query", "--state-dir", &dir, "--request-id", "r1"], None);
    assert_eq!(view["state"], "completed");
    assert_eq!(view["receipt"]["outcome"], "not_run");

    // replaying the identical receipt is a duplicate
    let (code, replay) = run(
        &["complete", "--state-dir", &dir, "--now", "111"],
        Some(&not_run),
    );
    assert_eq!(code, 0);
    assert_eq!(replay["result"], "duplicate");

    // explicit controlled-executor simulation can record a pass
    let (_, _) = run(
        &["enqueue", "--state-dir", &dir, "--now", "200"],
        Some(&request("r2")),
    );
    let (_, claim2) = run(
        &[
            "claim",
            "--state-dir",
            &dir,
            "--now",
            "200",
            "--worker",
            "w1",
        ],
        None,
    );
    let pass2 = receipt_from_claim(&claim2, "passed", None, true);
    let (code, accepted) = run(
        &[
            "complete",
            "--state-dir",
            &dir,
            "--now",
            "210",
            "--trusted-executor",
            "w1",
        ],
        Some(&pass2),
    );
    assert_eq!(code, 0, "{accepted}");
    assert_eq!(accepted["receipt"]["outcome"], "passed");
    let (_, view) = run(&["query", "--state-dir", &dir, "--request-id", "r2"], None);
    assert_eq!(view["receipt"]["outcome"], "passed");

    // `--offline-only` revokes the simulated trust again: a later attempt to
    // record a passing receipt is refused, and offline never issues verdicts.
    let (_, _) = run(
        &["enqueue", "--state-dir", &dir, "--now", "220"],
        Some(&request("r2b")),
    );
    let (_, claim2b) = run(
        &[
            "claim",
            "--state-dir",
            &dir,
            "--now",
            "220",
            "--worker",
            "w1",
        ],
        None,
    );
    let pass2b = receipt_from_claim(&claim2b, "passed", None, true);
    let (code, refused_again) = run(
        &[
            "complete",
            "--state-dir",
            &dir,
            "--now",
            "230",
            "--offline-only",
        ],
        Some(&pass2b),
    );
    assert_eq!(code, 1, "{refused_again}");
    assert!(refused_again["error"]
        .as_str()
        .unwrap()
        .contains("not a trusted controlled executor"));
    // The offline queue accepts the same lease with a not_run receipt.
    let not_run2b = receipt_from_claim(&claim2b, "not_run", None, false);
    let (code, accepted2b) = run(
        &["complete", "--state-dir", &dir, "--now", "230"],
        Some(&not_run2b),
    );
    assert_eq!(code, 0, "{accepted2b}");
    assert_eq!(accepted2b["receipt"]["outcome"], "not_run");

    // reap on an expired lease requeues with the next epoch
    let (_, _) = run(
        &["enqueue", "--state-dir", &dir, "--now", "300"],
        Some(&request("r3")),
    );
    let (_, claim3) = run(
        &[
            "claim",
            "--state-dir",
            &dir,
            "--now",
            "300",
            "--worker",
            "w1",
        ],
        None,
    );
    assert_eq!(claim3["lease"]["expires_at"], 330);
    let (code, reaped) = run(&["reap", "--state-dir", &dir, "--now", "331"], None);
    assert_eq!(code, 0);
    assert_eq!(reaped["requeued"], json!(["r3"]));
    let (_, claim4) = run(
        &[
            "claim",
            "--state-dir",
            &dir,
            "--now",
            "332",
            "--worker",
            "w2",
        ],
        None,
    );
    assert_eq!(claim4["lease"]["epoch"], 2);

    std::fs::remove_dir_all(&dir).ok();
}
