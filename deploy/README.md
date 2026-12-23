# Volunteer draft deployment

Build with `cargo build --locked --release --bin pm-draft-server`. Install the binary under `/opt/proofmesh-draft/` and the systemd unit under `/etc/systemd/system/`. Provision a random server-only `PM_DRAFT_SUBMIT_TOKEN` of at least 32 characters in the root-only `/etc/proofmesh/pm-draft-server.env`. The same machine must serve ProofMesh Host on loopback port 8788 or the configured `PM_DRAFT_HOST_PORT`.

Start the unit and include `pm-draft.nginx` (Nginx) or import `pm-draft.caddy` (Caddy) inside the participant HTTPS server. Reserve these five locations for the volunteer service, deny non-POST methods, and block public `/internal` and `/internal/*` with 404. Keep the trusted verifier on a separate origin. Validate Nginx or Caddy and reload. Check that anonymous enrollment returns 401 and public access to the internal API returns 404. Deploy the participant client after these checks. Roll back the installer first, then restore the previous proxy configuration and stop the draft unit.

The loopback API on port 8792 accepts a server-only Bearer credential. POST to `/internal/drafts` with a JSON object containing the Lean source string `source` and an array of declaration strings `signatures`. Poll `GET /internal/drafts/{request_id}`. Only send public, shareable drafts. Do not use personal or confidential work. Participants can read the draft source and can report arbitrary outcomes. The adapter never signs a result. All results are untrusted, even if the compiler reports success.

The queue is transient. Pending drafts and results expire after 30 minutes. Assignments expire after 120 seconds without renewal. A lost assignment can be retried up to three attempts. Clients must resubmit after a service restart. The original trusted queue, receipt key, and formal submission path are independent.

The worker presents its own draft-only PAT to the same HTTPS origin. The adapter checks Host identity on each request and binds leases to the credential. The enrollment probe checks that the client can run Lean. It is not an attestation of the volunteer. Revoke the PAT to disconnect a participant.

## Role-aware participant deployment

To support live promotion, build the bridge and the draft adapter from the same revision with `cargo build --release --locked -p pm-verifier-server --bins`. Deploy the adapter as above and install `pm-legacy-verifier-bridge` using the supplied service unit. The draft-only deployment scripts do not install the bridge.

In its protected environment file, point `PM_LEGACY_HOST_URL` at the local Host, `PM_DRAFT_URL` at the local draft adapter (8792) and `PM_VERIFY_URL` at the internal lean436 L1 queue (8791). Configure the corresponding `PM_DRAFT_SUBMIT_TOKEN` and `PM_VERIFY_WORKER_TOKEN` only on the service. Set `PM_LEGACY_BRIDGE_TOKEN` to match the Host's `PM_VERIFIER_POOL_TOKEN`, and point `PM_VERIFIER_POOL_URL` at the bridge (8793).

Check the bridge before directing the five public POST paths to 127.0.0.1:8793 using `PROOFMESH_DRAFT_UPSTREAM` or the equivalent Nginx upstream. Keep the remaining routes private. The Host's draft upstream stays on 8792. Verify that unauthenticated enrollment returns 401 and that internal paths are blocked. A draft credential still goes to the unsigned draft adapter.

Only grant the explicit trusted_verifier role to a PAT held by a trusted operator. All instances with that PAT share a single identity and slot. The probe tests compatibility, not honesty. On the next poll the bridge sends a fresh Mathlib probe before dispatching formal L1 work. A promoted participant polls the L1 queue exclusively. The service keeps its signing identity. The bridge logs the actual member, worker alias, request, attempt and epoch. Infra faults pause dispatch for 15 seconds, then 300 seconds on consecutive faults. Counters and cooldowns live in memory and expire after a day of inactivity or on restart.

For rollback, demote promoted participants first. Old trusted leases cannot renew or complete after demotion and will expire in the queue. Confirm draft polling, then direct only the five paths back to 8792. Keep the bridge for legacy workers.

Run `python3 tests/participant_trust.py target/debug /path/to/lean/bin /path/to/mathlib-project` after building the debug binaries with `cargo build --workspace --bins --locked`. The local test requires a free loopback port 8792, Lean 4.36.0 and a prebuilt Mathlib project. It simulates Host roles and runs the real services, worker and compiler.
