# M2 publication lifecycle and implementation plan

Status: agreed design; Steps 1–7 are implemented on the current branch. The
remaining M2 boundary is live testnet evidence, deployment supervision, and
reference-script demonstration.
Reviewed against the local checkout on 2026-12-21. Checkboxes below represent
implementation, not approval of the design. This document does not close an issue.

## Purpose and decisions

A package gives a script a discoverable identity. A release identifies immutable
executable bytes and optional interface/documentation artifacts. A deployment
registration declares where that executable exists on-chain. Verification records
what the Registry subsequently observed about that declaration.

- A package may exist with no releases.
- Every published release must have exactly one executable attachment for this
  initial model. Multiple executable variants require separate releases until a
  deliberate variant model is designed.
- IDL and binding manifest attachments remain optional. No-IDL scripts are
  first-class releases, but they must still supply an executable.
- A release may have zero, one, or multiple registered deployments. Publication
  does not deploy a CKB transaction.
- Release metadata and artifact attachments are frozen at publication. Later
  deployment registrations and verification observations are separate records.
- Each deployment explicitly references the executable attachment belonging to
  its release. It cannot refer to an unrelated release or artifact kind.
- No deployment means no chain-verification job. Upload validation currently
  happens in the HTTP request; it is not a background upload job.
- Legacy scripts use the same flow: obtain the existing deployed executable bytes
  and publish them unchanged. Rebuilding, binding, and redeployment are unnecessary.
- The absence of a registered deployment is not proof that a script is undeployed.
  Use the label **No deployment registered**, not **Undeployed**.

This supersedes the M1 requirement that every release declare a deployment and
the previously discussed allowance for executable-free releases. The existing
[API reference](API.md) and [M1 data model](M1_DATA_MODEL.md) describe the current
implementation until the steps below are delivered.

## Evidence and trust boundaries

Keep these results independent:

| Result | What it establishes | What it does not establish |
| --- | --- | --- |
| Artifact validation | Exact stored bytes, digest, size, and applicable format checks | On-chain existence or code safety |
| Local bundle consistency | Uploaded executable, IDL, and manifest agree where binding is claimed | Deployment of those bytes |
| Deployment inclusion/confirmations | A declared transaction/output was observed on the configured chain under the recorded confirmation policy | Permanent finality |
| Executable match | Code-cell data matches the release's required executable artifact | Authorship, advertised behavior, or source-build correspondence |
| Liveness | The output was live or spent at the recorded observation | An assurance it remains live indefinitely |
| IDL binding | The deployed executable commits to the published IDL bytes | Correct implementation of the interface or a security audit |
| Publisher attestation | An identified publisher asserts an interface relationship | Cryptographic binding |

For `data`, `data1`, and `data2`, check the selector against the CKB data hash.
For `type`, check the code cell's type-script hash against the selector, and
separately compare its executable bytes with the release artifact. Record the
observed data hash and outpoint in either case. The code cell's own lock-script
`code_hash` is not the executable's identity. Artifact SHA-256 and CKB data hashes
are different identifiers and must not be interchanged.

A GitHub publisher identity does not prove original authorship or control of the
deployment. All network checks are observations from the configured chain access;
consumers should be able to reproduce them through their own node/RPC.

## Implementation sequence

### 1. Correct the schema and establish the executable relationship

- [x] Add a forward migration removing `releases_require_deployment_reference`
  and its obsolete function; do not rewrite applied migrations.
- [x] Enforce exactly one `executable` attachment per published release. Combine
  at-most-one uniqueness with a deferred required-attachment check so release and
  attachment inserts can commit together. Retain artifact-kind compatibility.
- [x] Add a deployment-to-release-executable relationship with same-release and
  executable-role enforcement. Preserve immutable deployment declarations.
- [x] Extend audit vocabulary for deployment registration as needed.
- [x] Handle existing rows explicitly: pre-M2 releases without an executable are
  marked `legacy_without_executable` and remain readable without fabricating
  bytes or deleting history. Existing deployment references are backfilled only
  when exactly one executable attachment is unambiguous; unresolved references
  remain NULL and are excluded from current verification. An authorized,
  audited reconciliation process may add a real immutable executable artifact
  later, but no public route mutates the release or silently clears the marker.

Pass condition: zero-deployment releases with one executable can commit; missing,
multiple, wrong-kind, or cross-release executable associations cannot.

### 2. Correct publication admission and freeze the release artifacts

- [x] Allow `deployments` to be omitted or empty in `PublishReleaseRequest`.
  Remove the handler's nonempty deployment-list check.
- [x] Require the one executable, with optional IDL/manifest/other attachments.
  Preserve authorization, resource limits, exact-byte validation, audit
  atomicity, and rejection of immutable-release mutations.
- [x] Validate a supplied binding manifest against the actual artifacts it names;
  canonical manifest syntax alone is not proof of bundle consistency.
- [x] Keep bound IDL, manual/legacy interface attestation, and no-IDL paths
  distinct. Do not require a binding trailer on every executable.
- [x] Do not offer later artifact attachment/replacement as part of deployment
  registration. Different executable bytes require a new release.

Pass condition: both IDL and no-IDL releases can be published before deployment;
publication creates no chain claims and zero deployments create zero jobs.

### 3. Add authenticated deployment registration

Implemented endpoint:

```text
POST /namespaces/{namespace}/packages/{package}/releases/{version}/deployments
```

- [x] Accept network, transaction hash, output index, selector hash/type, and
  the release executable attachment reference. Return a stable deployment ID.
- [x] Require an active authenticated publisher. Namespace members are recorded
  as `publisher`; other authenticated publishers are recorded as `community`.
- [x] Support multiple outpoints/networks for the same immutable executable.
  Declare network support explicitly; M2 verification targets CKB testnet.
- [x] Define duplicate behavior: exact replay returns the existing registration
  without new jobs/audits; conflicting declarations for the same release/network/
  outpoint return `409`. Authorization still applies to replays.
- [x] Reuse this registration service for optional deployments supplied during
  release publication, so there is one validation and scheduling path.

Pass condition: authenticated later registration works, registration kind is
recorded, and concurrent/replayed requests do not create duplicate registrations.
Job creation remains Step 4.

### 4. Implement the durable job lifecycle (#12)

Current status: the durable job store, atomic enqueueing, lease claiming,
attempt history, fencing, recovery, and worker processor loop are implemented.
The worker performs RPC verification and never marks a job successful without
chain evidence.

- [x] Persist jobs and attempt history in PostgreSQL, with deduplication keys,
  scheduled times, leases, bounded concurrency, and lease recovery.
- [x] Insert registration, audit event, and initial job in one database
  transaction. Rollback must leave neither an orphan job nor an unscheduled
  committed registration.
- [x] Use ownership/fencing checks so an expired worker cannot publish stale
  results after a replacement worker takes over.
- [x] Connect `verification/retry.rs` to a running worker's persisted attempt
  counts and scheduling. Polling is not a failed execution; transient
  unavailable/reorg observations consume the bounded failure budget and are
  dead-lettered when exhausted.
- [x] Preserve failure details and add an explicitly audited dead-letter requeue
  endpoint restricted to the namespace owner.
- [x] Run the worker independently of request handling and implement graceful
  shutdown and lease-based interruption recovery. Operational metrics and
  deployment supervision remain follow-up work.

Pass condition: scheduling/recovery/exhaustion tests exercise real persisted
jobs and multiple worker claims, not just pure policy functions. The current
worker path, lease recovery, retry exhaustion, and audited requeue integration
exist; process-level signal-shutdown testing remains operational follow-up.

### 5. Implement bounded RPC access and deployment evidence (#12, #13)

- [x] Implement the RPC adapter with deadlines covering response reads, response
  size limits, concurrency limits, and endpoint genesis validation before use.
  Database/config agreement alone does not validate an RPC endpoint.
- [x] Resolve the transaction/output and establish a coherent canonical chain
  view; calculate confirmations and compare executable identity/bytes.
- [x] Check liveness independently, including for no-IDL releases. Preserve
  historical/spent records without presenting them as active deployments.
- [x] Persist claim evidence and attempt completion consistently. Record network,
  transaction/output, executable artifact, observed block/tip, threshold,
  observation time, and source identifier without endpoint secrets.
- [x] Wire in historical reorg supersession; preserve old claims. The worker
  retains the last included anchor, appends reorg observations, and links each
  replacement claim through `supersedes_claim_id`. Missing data or an RPC
  outage alone remains inconclusive rather than being classified as a reorg.
- [x] Schedule revalidation and define freshness/expiry. Registry claims receive
  an expiry time, and the worker requeues only previously successful jobs whose
  latest claims are stale; old evidence remains immutable.
- [x] Verify Binding Trailer 1 commitments against the exact release executable
  and IDL bytes after the observed cell bytes match, recording an immutable
  `idl_binding` claim with explicit trailer and observation evidence.
- [x] Record explicit publisher-issued legacy interface attestations separately
  from cryptographic binding, and expose them as `publisher_attested` in public
  release reads.

Pass condition: the adapter, worker, and leased-job persistence path produce
inspectable evidence for IDL and no-IDL deployments, with explicit failure
behavior. Revalidation scheduling, historical supersession, and live testnet
evidence remain.

### 6. Expose registration and verification separately

- [x] Add a derived release-level `deployment_registration` field (`none` or
  `registered`). Keep `deployments: []` when no reference exists.
- [x] Expose per-deployment inclusion/confirmation, executable match, liveness,
  and optional IDL-binding/attestation results, with observation times and
  freshness. Replace the hard-coded M1 pending projection only when evidence
  is actually available.
- [x] Do not store one package-wide verified flag. Versions and deployments can
  have different outcomes; package summaries must make aggregation explicit.
- [x] Retain last successful historical evidence during outages while making
  current unavailable/stale status clear. Do not present stale success as current.
- [x] Document request/response schemas in OpenAPI and update `API.md` examples
  when the routes and behavior ship.

### 7. Integrate the author workflow (#15)

- [x] Define CLI authentication against the Registry and implement a publishing
  command after the corrected HTTP contract is available.
- [x] Require an executable while allowing no IDL; reuse existing `bind`/`verify`
  for bound bundles. Publishing must not implicitly bind or deploy anything.
- [x] Add registration of an already-deployed outpoint and verification-status
  retrieval. Demonstrate publish-first and deploy-first workflows.
- [ ] Keep an optional deployment helper as a separately scoped follow-up; it
  must distinguish artifact selection, signing/submission, and registration.

### 8. Complete regression tests, documentation, and evidence (#12–#16)

- [x] Update M1 fixtures that currently allow executable-free releases. Preserve
  no-IDL coverage by supplying an executable without an IDL.
- [x] Test publication before deployment, later registration, no-IDL legacy
  binaries, immutability, permissions, duplicates, and transactional failures.
- [x] Test expired leases, duplicate scheduling, bounded RPC failures, and
  retry/dead-letter primitives. Worker interruption and running-loop recovery
  remain pending.
- [x] Test data/type selector helpers, byte matches/mismatches, pending/missing/
  spent cells, confirmation progression, and no-IDL deployment verification.
- [x] Document consumer verification: download exact executable bytes; fetch the
  referenced chain data using the correct network; reproduce selector and byte
  checks; inspect confirmations/liveness; independently verify IDL binding when
  present. Explain RPC trust and all unavailable/stale cases.
- [ ] Link implementation PRs and passing integration evidence. Complete the
  reference-script testnet demonstration and M2 report under #16; live testnet
  evidence and deployment supervision/observability remain outstanding.

Local bundle validation, on-chain IDL binding, and legacy attestation now
integrate with #14. Usage statistics and candidate discovery are separate work,
not prerequisites silently added to #12/#13 here.

## Current issue assessment

Issues #12 and #13 are implemented in the local checkout and are ready for
closure after CI/database evidence is attached. Live testnet evidence remains
the deployment/reporting boundary for M2.

### #12 — Retryable verification worker and job lifecycle

| Acceptance criterion | Current evidence | Status |
| --- | --- | --- |
| Persist jobs, leasing/concurrency, idempotency, retries, attempt history | PostgreSQL jobs/attempts, leases, fencing, retry policy, worker processing, and audited dead-letter requeue are implemented | Implemented |
| Configurable testnet RPC, bounded timeouts/resources | `CkbRpcClient` validates genesis, applies request deadlines, bounds response bytes, and keeps endpoint labels non-secret | Implemented |
| Transient outages are retryable, not successful/permanently false | Worker routes unavailable/reorg observations through `RetryPolicy`; pending/included observations remain polling | Implemented |
| Duplicate scheduling, interruption/recovery, exhaustion, stale evidence tests | M1 integration coverage exercises deduplication, lease recovery/fencing, retry-to-dead-letter, audited requeue, and pending worker processing | Implemented |

### #13 — Deployment evidence with or without IDL

| Acceptance criterion | Current evidence | Status |
| --- | --- | --- |
| Resolve code cells and verify executable identity | `observe_deployment` resolves transaction/output, checks canonical inclusion, selector identity, and exact executable bytes | Implemented |
| Record outpoint/network/block/threshold/time evidence | `complete_with_evidence` appends immutable claim snapshots and fences completion to the lease | Implemented |
| Check liveness and retain spent history without active presentation | Observer records live/dead/unknown independently; stale claims are revalidated without rewriting history | Implemented |
| Explicit missing/pending/reorg/stale/RPC-failure handling | Pending, unavailable, failed, spent, non-canonical-inclusion, supersession, and freshness states are explicit | Implemented |
| Test IDL/no-IDL deployments and document independent verification | M1 tests cover publication/public reads, not chain verification; consumer workflow still needs implementation evidence | Incomplete |

### Step 6 — Public registration and verification projection

The read handlers now derive `deployment_registration` from the existence of
deployment declarations and project the latest registry claims per deployment.
They expose independent inclusion, identity, liveness, and IDL-binding states,
observation timestamps, and a freshness marker. No claim rows still render as
pending, while stale verified observations are downgraded to unavailable for
the current response and remain preserved in the immutable claim history.

### Step 7 — CLI author workflow

`ckb-idl-cli` now provides Registry `publish`, `register-deployment`, `status`,
and `ping` commands. Publication requires an executable, accepts optional exact
IDL/manifest artifacts, and never submits a transaction or implicitly binds an
executable. Authentication currently uses the Registry's opaque browser session
cookie; a dedicated long-lived CLI/API token remains a future auth feature.

Relevant implementation: [configuration](../server/src/config.rs),
[network bootstrap](../server/src/db/database.rs),
[evidence and confirmation policy](../server/src/verification.rs),
[reorg policy](../server/src/verification/reorg.rs),
[retry policy](../server/src/verification/retry.rs),
[RPC module](../server/src/rpc.rs), and
[current public projection](../server/src/read.rs).
