# Volunteer draft deployment

Build with `cargo build --locked --release --bin pm-draft-server`. Install the binary under `/opt/proofmesh-draft/` and the systemd unit under `/etc/systemd/system/`. Provision a random server-only `PM_DRAFT_SUBMIT_TOKEN` of at least 32 characters in the root-only `/etc/proofmesh/pm-draft-server.env`. The same machine must serve ProofMesh Host on loopback port 8788 or the configured `PM_DRAFT_HOST_PORT`.

Start the unit and include `pm-draft.nginx` (Nginx) or import `pm-draft.caddy` (Caddy) inside the participant HTTPS server. Reserve these five locations for the volunteer service, deny non-POST methods, and block public `/internal` and `/internal/*` with 404. Keep the trusted verifier on a separate origin. Validate Nginx or Caddy and reload. Check that anonymous enrollment returns 401 and public access to the internal API returns 404. Deploy the participant client after these checks. Roll back the installer first, then restore the previous proxy configuration and stop the draft unit.

The loopback API on port 8792 accepts a server-only Bearer credential. POST to `/internal/drafts` with a JSON object containing the Lean source string `source` and an array of declaration strings `signatures`. Poll `GET /internal/drafts/{request_id}`. Only send public, shareable drafts. Do not use personal or confidential work. Participants can read the draft source and can report arbitrary outcomes. The adapter never signs a result. All results are untrusted, even if the compiler reports success.

The queue is transient. Pending drafts and results expire after 30 minutes. Assignments expire after 120 seconds without renewal. A lost assignment can be retried up to three attempts. Clients must resubmit after a service restart. The original trusted queue, receipt key, and formal submission path are independent.

The worker presents its own draft-only PAT to the same HTTPS origin. The adapter checks Host identity on each request and binds leases to the credential. The enrollment probe checks that the client can run Lean. It is not an attestation of the volunteer. Revoke the PAT to disconnect a participant.
