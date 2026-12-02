# M1 completion evidence

M1 delivers the registry publication core: authenticated authors publish
immutable package releases and public consumers resolve their declarations and
exact artifact bytes.

## Delivered surface

- GitHub OAuth with PKCE, browser nonce binding, opaque Redis sessions, and
  namespace authorization.
- Namespace ownership, publisher membership, and package creation.
- Exact-byte, content-addressed artifact upload with immutable metadata.
- Transactional release publication with deployment declarations and optional
  artifact attachments.
- Public paginated namespace/package/release resolution and public artifact
  metadata/content retrieval.
- Explicit pending verification projections; M1 does not imply chain truth.

## Repeatable evidence

The `m1_schema_enforces_publication_boundaries` integration test creates an
authenticated publisher, namespace, package, artifact, and release. It then
retrieves the release and exact artifact bytes through public HTTP routes.

The fixture demonstrates both required M1 publication cases:

1. A release with a canonical IDL attachment, where `idl_sha256` equals the
   uploaded digest and `idl_binding` is `pending`.
2. A release without an IDL attachment, where `idl_sha256` is `null` and
   `idl_binding` is `not_applicable`.
3. Public pagination across a continuation cursor, plus invalid limit/cursor
   error responses.

Run the evidence suite locally against disposable services:

```sh
docker compose exec postgres createdb -U registry script_registry_test
TEST_DATABASE_URL=postgres://registry:registry-local-password@localhost:5432/script_registry_test \
TEST_REDIS_URL=redis://127.0.0.1:6380/15 \
  cargo test --manifest-path server/Cargo.toml --test m1_schema --locked
```

The test refuses a database other than `script_registry_test` before resetting
its schema. CI provisions PostgreSQL and Redis and runs the same target.

## Validation commands

```sh
cargo fmt --manifest-path server/Cargo.toml --all -- --check
cargo test --manifest-path server/Cargo.toml --locked
cargo build --manifest-path server/Cargo.toml --locked
docker compose config --quiet
```

## Explicit M1 boundary

M1 stores publisher declarations. It does **not** verify transaction inclusion,
code identity, confirmations, liveness, Binding Trailer commitments, or an IDL
binding. Public release projections therefore return `pending` verification
states, or `not_applicable` for IDL binding when a release has no IDL. Those
claims and their evidence are M2 work.
