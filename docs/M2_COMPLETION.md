# M2 delivery evidence

This report records the M2 work currently implemented in the local checkout.
It is an evidence report, not a claim that the Registry has been deployed or
that CKB testnet verification has been demonstrated.

## Delivered in code

- M2 migrations `0010`–`0013` establish the executable relationship, deployment
  registration metadata, and durable verification-job/attempt tables.
- Releases require exactly one executable artifact while IDL and manifest
  attachments remain optional. Legacy pre-M2 rows have an explicit
  `legacy_without_executable` migration policy.
- Authenticated publisher and community deployment registration are exposed;
  exact replays are idempotent and conflicting declarations are rejected.
- Verification jobs support deduplication, leasing, expired-lease recovery,
  fencing, retry/poll/dead-letter outcomes, and atomic evidence/claim writes.
- A separate `worker` binary now runs the claim → artifact-load → RPC-observe →
  evidence-completion loop with graceful shutdown and bounded concurrency.
- The bounded CKB RPC adapter validates genesis, applies request deadlines,
  limits response size/concurrency, resolves transaction/output observations,
  compares executable bytes and selectors, and records explicit pending,
  unavailable, failed, spent, and reorged states.
- Public reads expose registration separately from per-deployment verification,
  observation timestamps, and freshness.
- The worker verifies Binding Trailer 1 commitments against the exact published
  executable and IDL bytes after the observed cell bytes match, then records an
  immutable `idl_binding` claim with trailer and observation evidence.
- Authenticated namespace publishers can record explicit
  `legacy_interface_attestation` claims. Public release reads expose these as
  `publisher_attested`, distinct from cryptographic `idl_binding` verification.
- `ckb-idl-cli` now provides `publish`, `register-deployment`, `status`, and
  `ping`, while preserving exact-byte local bind/verify behavior. Publication
  never implicitly binds or deploys.

## Automated evidence

From the Registry repository:

```sh
cargo fmt --manifest-path server/Cargo.toml --all -- --check
cargo test --manifest-path server/Cargo.toml --lib --locked
cargo test --manifest-path server/Cargo.toml --test m1_schema --no-run --locked
```

The library suite covers RPC genesis/deadline/response handling, selector and
type-hash helpers, confirmation and evidence validation, retry policy, reorg
transitions, IDL-binding claim construction, legacy-attestation projection,
job claim-status mapping, public verification projection, and freshness
handling. The `m1_schema` target covers publication before
deployment, later registration, no-IDL releases, community registration,
duplicate/conflicting declarations, lease recovery/fencing/dead-letter state,
audited dead-letter requeue, public verification projection, and pagination/error
responses. Running that
integration test requires the disposable PostgreSQL/Redis environment described
in `docs/M1_COMPLETION.md`.

From the CLI repository:

```sh
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
LD_LIBRARY_PATH=/home/linuxbrew/.linuxbrew/opt/openssl@4/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH} \
  cargo test --locked
```

The CLI suite covers local bundle publication, validation, Registry argument
parsing, session-cookie configuration, URL-prefix handling, and the Registry
commands. The OpenSSL path is required only because the published
`ckb-idl-client` dependency currently links the system OpenSSL backend on this
development machine.

## Consumer-side verification procedure

A consumer can independently check a deployment without trusting the Registry's
summary:

1. Fetch the release and exact executable artifact bytes from the public routes.
2. Resolve the registered network, transaction hash, and output index through an
   RPC endpoint whose genesis hash matches the declared network.
3. Fetch the live cell and compare its exact data bytes with the executable
   artifact.
4. Recompute the CKB selector using the declared `hash_type` (`data`, `data1`,
   `data2`, or `type`) and compare it with the registered code hash.
5. Check the inclusion block, current tip, confirmation threshold, and live/dead
   cell status independently.
6. When an IDL is present, download its exact bytes and independently verify the
   Binding Trailer commitment and manifest, if supplied.

`pending`, `unavailable`, `stale`, `spent`, and `reorged` are explicit states;
none should be presented as a current successful deployment.

## Remaining M2 boundary

The following are deliberately not marked complete:

- production worker deployment/observability and broader interruption/restart
  evidence;
- a live CKB testnet reference-script demonstration and deployed-service
  evidence.

Those items require the worker/runtime and testnet environment, not another
publication-schema change.
