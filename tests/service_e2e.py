"""Linux CI: actual server, actual worker, pinned Lean. Only synthetic inputs."""
import hashlib
import hmac
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from urllib.request import Request, urlopen
from urllib.error import HTTPError

server, worker, lean = map(lambda p: str(Path(p).resolve()), sys.argv[1:])
submit, execute, key = [secrets.token_hex(32) for _ in range(3)]
with socket.socket() as s:
    s.bind(("127.0.0.1", 0))
    addr = "127.0.0.1:" + str(s.getsockname()[1])


def post(op, obj, token, expected=200):
    req = Request(f"http://{addr}/v1/{op}", json.dumps(obj).encode(),
                  {"Content-Type": "application/json", "Authorization": "Bearer " + token})
    try:
        with urlopen(req, timeout=15) as r:
            assert r.status == expected, op
            return json.load(r)
    except HTTPError as err:
        if err.code != expected:
            raise


def start():
    proc = subprocess.Popen([server], env=server_env)
    for _ in range(100):
        try:
            post("claim", {}, submit, 401)
            return proc
        except OSError:
            time.sleep(.05)
    proc.terminate()
    proc.wait()
    raise RuntimeError("server did not start")


def stop(proc):
    proc.terminate()
    proc.wait(5)


with tempfile.TemporaryDirectory() as td:
    root = Path(td)
    workspace = root / "workspace"
    plans = root / "plans"
    state = root / "state"
    for directory in [workspace, plans, state]:
        directory.mkdir()
    pin = "leanprover/lean4:v4.36.0"
    (workspace / "lean-toolchain").write_text(pin)
    (workspace / "lake-manifest.json").write_bytes(b"{}")
    (workspace / ".proofmesh-revision").write_text("a"*40)
    server_env = dict(PM_VERIFY_BIND=addr, PM_VERIFY_STATE=str(state),
                      PM_VERIFY_SUBMIT_TOKEN=submit, PM_VERIFY_WORKER_TOKEN=execute,
                      PM_VERIFY_RECEIPT_KEY=key, PM_VERIFY_WORKER_ID="worker",
                      PM_VERIFY_CAPABILITY="lean4:l1", PM_VERIFY_ENVIRONMENT="lean436")
    worker_env = dict(PM_VERIFY_URL="http://" + addr, PM_VERIFY_PLANS=str(plans),
                      PM_VERIFY_WORKER_TOKEN=execute, PM_VERIFY_WORKER_ID="worker")
    proc = start()
    try:
        for n, (proof, outcome) in enumerate([("by trivial", "passed"), ("by sorry", "failed")]):
            source = f"theorem goal : True := {proof}\n"
            rid = f"e2e-{n}"
            job = dict(schema_version=1, project_id="sample", bench_id="lean4-proof",
                       manifest_version="1", request_id=rid, work_id=rid, work_version=1,
                       delivery_id=rid, environment_id="lean436", capability="lean4:l1",
                       content_sha256=hashlib.sha256(source.encode()).hexdigest())
            plan = dict(request=job, source=source, signatures=["theorem goal : True"],
                        lean=lean, directory=str(workspace), toolchain=pin, revision="a"*40,
                        manifest_sha256=hashlib.sha256(b"{}").hexdigest())
            (plans / (hashlib.sha256(rid.encode()).hexdigest()+".json")).write_text(json.dumps(plan))
            post("enqueue", job, execute, 401)
            post("enqueue", job, "incorrect", 401)
            assert post("enqueue", job, submit)["status"] == "enqueued"
            assert post("enqueue", job, submit)["status"] == "replayed"
            post("complete", dict(job, outcome="passed", trusted=True), submit, 401)
            subprocess.run([worker, "--service-once"], env=worker_env, check=True, timeout=100)
            result = post("status", {"request_id": rid}, submit)
            assert result["state"] == "completed", result
            signed = result["signed"]
            mac = hmac.digest(key.encode(), b"pm-verifier-v1\n"+signed["payload"].encode(), "sha256")
            assert hmac.compare_digest(mac.hex(), signed["mac"])
            receipt = json.loads(signed["payload"])
            assert all(receipt[k] == v for k,v in job.items())
            assert receipt["trusted"] and receipt["outcome"] == outcome, receipt
            print(rid, receipt["outcome"])
        stop(proc)
        proc = start()
        assert post("status", {"request_id": rid}, submit) == result
    finally:
        stop(proc)

    # Second isolated instance: Lab Runner Contract v1 external runner (lab725:holdout-check).
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:" + str(s.getsockname()[1])
    runner_state = root / "runner_state"
    runner_state.mkdir()
    runner_input = root / "holdout.json"
    runner_input.write_bytes(b'{"candidate":"synthetic"}\n')
    runner_script = root / "runner.py"
    runner_script.write_text(
        "import hashlib, json, sys\n"
        "job = json.load(sys.stdin)\n"
        "d = hashlib.sha256(b'cfg').hexdigest()\n"
        "print(json.dumps({'schema_version': 1, 'request_id': job['request_id'], "
        "'config_sha256': d, 'result_sha256': d, 'outcome': 'passed'}))\n"
    )
    server_env = dict(PM_VERIFY_BIND=addr, PM_VERIFY_STATE=str(runner_state),
                      PM_VERIFY_SUBMIT_TOKEN=submit, PM_VERIFY_WORKER_TOKEN=execute,
                      PM_VERIFY_RECEIPT_KEY=key, PM_VERIFY_WORKER_ID="runner-worker",
                      PM_VERIFY_CAPABILITY="lab725:holdout-check", PM_VERIFY_ENVIRONMENT="runner-v1")
    worker_env = dict(PM_VERIFY_URL="http://" + addr, PM_VERIFY_PLANS=str(plans),
                      PM_VERIFY_WORKER_TOKEN=execute, PM_VERIFY_WORKER_ID="runner-worker")
    proc = start()
    try:
        rid = "e2e-runner-0"
        job = dict(schema_version=1, project_id="sample", bench_id="parity-725",
                   manifest_version="0.1.0", request_id=rid, work_id=rid, work_version=1,
                   delivery_id=rid, environment_id="runner-v1", capability="lab725:holdout-check",
                   content_sha256=hashlib.sha256(runner_input.read_bytes()).hexdigest())
        plan = dict(request=job, program=sys.executable, args=[str(runner_script)],
                    input_file=str(runner_input), timeout_secs=15, max_output_bytes=16384)
        (plans / (hashlib.sha256(rid.encode()).hexdigest() + ".json")).write_text(json.dumps(plan))
        # Reject capability spoofing against the isolated runner queue.
        spoof = dict(job, request_id="e2e-spoof", capability="lean4:l1")
        post("enqueue", spoof, submit, 422)
        assert post("enqueue", job, submit)["status"] == "enqueued"
        subprocess.run([worker, "--service-once"], env=worker_env, check=True, timeout=60)
        rres = post("status", {"request_id": rid}, submit)
        assert rres["state"] == "completed", rres
        rsig = rres["signed"]
        rmac = hmac.digest(key.encode(), b"pm-verifier-v1\n" + rsig["payload"].encode(), "sha256")
        assert hmac.compare_digest(rmac.hex(), rsig["mac"])
        rreceipt = json.loads(rsig["payload"])
        assert rreceipt["capability"] == "lab725:holdout-check" and rreceipt["outcome"] == "passed"
        print(rid, rreceipt["outcome"])
    finally:
        stop(proc)
