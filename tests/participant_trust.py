"""Local integration test. Pass the binary directory, Lean bin and a pinned Mathlib workspace."""
import hashlib
import hmac
import http.server
import json
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def post(addr, path, token, payload=None, expected=200):
    req = Request(addr + path, json.dumps(payload or {}).encode(), {
        "Authorization": "Bearer " + token, "Content-Type": "application/json",
        "X-PM-Draft-Capabilities": "client-memory-mb",
    })
    try:
        with urlopen(req, timeout=20) as resp:
            assert resp.status == expected
            return json.loads(resp.read() or b"null"), resp.headers
    except HTTPError as err:
        if err.code != expected:
            raise
        return None, err.headers


class Host(http.server.BaseHTTPRequestHandler):
    role = "draft_verifier"

    def log_message(self, *args):
        pass

    def do_GET(self):
        assert self.path == "/api/health"
        assert self.headers["Authorization"] in {"Bearer " + pat, "Bearer " + peer}
        self.send_response(200)
        self.end_headers()
        self.wfile.write(json.dumps(dict(ok=True, member_id="test", role="planner",
                                         roles=["planner", self.role])).encode())


def start(binary, addr, **env):
    proc = subprocess.Popen([bins / binary], env=env)
    processes.append(proc)
    for _ in range(100):
        assert proc.poll() is None, binary
        try:
            with socket.create_connection(("127.0.0.1", int(addr.split(":")[-1])), 1):
                return
        except OSError:
            time.sleep(.05)
    raise TimeoutError(binary)


def run_plan():
    plan, headers = post(bridge, "/v1/draft/plan", pat)
    assert plan and "memory_mb" not in plan
    manifest = hashlib.sha256((workspace / "lake-manifest.json").read_bytes()).hexdigest()
    plan.update(lean=str(lean / "lean"), lake=str(lean / "lake"), directory=str(workspace),
                toolchain=(workspace / "lean-toolchain").read_text().strip(),
                memory_mb=8192, revision=manifest[:40], manifest_sha256=manifest)
    (plans / (headers["x-plan-file"] + ".json")).write_text(json.dumps(plan))
    subprocess.run([bins / "pm-worker", "--service-once"], check=True, timeout=150, env=dict(
        PM_VERIFY_URL=bridge, PM_VERIFY_WORKER_ID=worker_id,
        PM_VERIFY_WORKER_TOKEN=pat, PM_VERIFY_PLANS=str(plans)))
    return plan["request"]["request_id"]


if __name__ == "__main__":
    bins, lean, workspace = [Path(arg).resolve() for arg in sys.argv[1:]]
    pat = "pmt_" + secrets.token_hex(32)
    peer = "pmt_" + secrets.token_hex(32)
    submit, executor, signing, drafts = [secrets.token_hex(32) for _ in range(4)]
    bridge = f"http://127.0.0.1:{port()}"
    trusted = f"http://127.0.0.1:{port()}"
    draft = "http://127.0.0.1:8792"
    processes = []
    with tempfile.TemporaryDirectory() as td, http.server.HTTPServer(("127.0.0.1", 0), Host) as auth:
        threading.Thread(target=auth.serve_forever, daemon=True).start()
        plans = Path(td) / "plans"
        plans.mkdir()
        (Path(td) / "queue").mkdir()
        try:
            start("pm-verifier-server", trusted, PM_VERIFY_BIND=trusted[7:],
                  PM_VERIFY_STATE=td + "/queue", PM_VERIFY_SUBMIT_TOKEN=submit,
                  PM_VERIFY_WORKER_TOKEN=executor, PM_VERIFY_RECEIPT_KEY=signing,
                  PM_VERIFY_RECEIPT_KEY_ID="test", PM_VERIFY_WORKER_ID="queue",
                  PM_VERIFY_CAPABILITY="lean4:l1", PM_VERIFY_ENVIRONMENT="lean436")
            start("pm-draft-server", draft, PM_DRAFT_SUBMIT_TOKEN=drafts,
                  PM_DRAFT_HOST_PORT=str(auth.server_port))
            start("pm-legacy-verifier-bridge", bridge, PM_LEGACY_BRIDGE_BIND=bridge[7:],
                  PM_LEGACY_HOST_URL=f"http://127.0.0.1:{auth.server_port}",
                  PM_VERIFY_URL=trusted, PM_VERIFY_WORKER_TOKEN=executor,
                  PM_DRAFT_URL=draft, PM_DRAFT_SUBMIT_TOKEN=drafts)
            worker_id = post(bridge, "/v1/draft/enroll", pat)[0]["worker_id"]
            run_plan()
            assert post(bridge, "/v1/draft/enroll", pat)[0]["ready"]
            print("draft probe passed")
            source = "theorem participant_example : True := by trivial\n"
            job = dict(schema_version=1, project_id="sample", bench_id="lean4-proof",
                       manifest_version="1", work_id="one", work_version=1, delivery_id="one",
                       request_id="one", environment_id="lean436", capability="lean4:l1",
                       content_sha256=hashlib.sha256(source.encode()).hexdigest())
            payload = dict(request=job, source=source, signatures=["theorem participant_example : True"])
            post(trusted, "/v1/enqueue-lean", submit, payload)
            post(bridge, "/v1/draft/plan", pat, expected=204)
            Host.role = "trusted_verifier"
            assert run_plan().startswith("probe-")
            assert post(bridge, "/v1/draft/enroll", pat)[0]["ready"]
            post(bridge, "/v1/draft/plan", pat)
            first = post(bridge, "/v1/claim", pat)[0]["lease"]
            fault = dict(job, worker_id=worker_id, lease_id=first["lease_id"], epoch=first["epoch"],
                         attempt=first["attempt"], outcome="infra_fault", trusted=False,
                         failure_class="environment")
            post(bridge, "/v1/complete", pat, fault, 204)
            post(bridge, "/v1/draft/plan", pat, expected=429)
            pat, peer = peer, pat
            worker_id = post(bridge, "/v1/draft/enroll", pat)[0]["worker_id"]
            assert run_plan().startswith("probe-")
            assert run_plan() == "one"
            result = post(trusted, "/v1/status", submit, {"request_id": "one"})[0]
            signed = result["signed"]
            assert hmac.compare_digest(signed["mac"], hmac.digest(signing.encode(), b"pm-verifier-v1\n" + signed["payload"].encode(), "sha256").hex())
            assert json.loads(signed["payload"])["outcome"] == "passed"
            assert json.loads(signed["payload"])["attempt"] == 2
            print("trusted probe, fault cooldown, peer retry and signed L1 passed")
            job.update(request_id="two", delivery_id="two")
            post(trusted, "/v1/enqueue-lean", submit, payload)
            post(bridge, "/v1/draft/plan", pat)
            assignment = post(bridge, "/v1/claim", pat)[0]
            lease = assignment["lease"]
            renewal = dict(request_id="two", lease_id=lease["lease_id"])
            assert post(bridge, "/v1/renew", pat, renewal)[0]["worker_id"] == worker_id
            receipt = dict(job, worker_id=worker_id, lease_id=lease["lease_id"], epoch=lease["epoch"],
                           attempt=lease["attempt"], outcome="passed", trusted=True)
            post(bridge, "/v1/complete", pat, dict(receipt, epoch=lease["epoch"] + 1), 409)
            Host.role = "draft_verifier"
            post(bridge, "/v1/renew", pat, renewal, 409)
            post(bridge, "/v1/complete", pat, receipt, 409)
            assert not post(trusted, "/v1/status", submit, {"request_id": "two"})[0].get("signed")
            enrollment = post(bridge, "/v1/draft/enroll", pat)[0]
            assert enrollment["worker_id"] == worker_id and not enrollment.get("trusted")
            print("demotion blocks renewal and completion")
        finally:
            for child in reversed(processes):
                child.terminate()
                child.wait(10)
            auth.shutdown()
