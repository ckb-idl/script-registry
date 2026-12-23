# CKB Script Registry

Testnet-first infrastructure for publishing and discovering CKB script
interfaces. M1 provides authenticated publication, public namespace/package/
release resolution, exact artifact retrieval, and explicit pending verification
states while independent CKB verification remains M2 work.

## Local development

Requirements: Rust stable and Docker Engine/Desktop with Docker Compose v2.
Run these commands from the repository root:

```sh
cp .env.example .env
docker compose up -d --wait
cargo run --manifest-path server/Cargo.toml --locked
```

In another terminal:

```sh
curl --fail http://localhost:3000/health
```

Compose starts PostgreSQL 17 Alpine and Redis 7 Alpine, published at
`127.0.0.1:5432` and `127.0.0.1:6380` by default. PostgreSQL uses a persistent Docker
volume; Redis is used for rate limiting and does not persist data. The API runs
directly with Cargo, so ordinary development does not build a Rust container image.

The API requires the settings in `.env.example`; copy it to `.env` before
starting. Local credentials are development-only defaults. Use distinct secrets
and HTTPS endpoints in deployed environments. `GET /health` reports process
liveness; `GET /health/ready` checks PostgreSQL, Redis, and object storage.

Interactive API documentation is available at `http://localhost:3000/api-docs/`
and the generated OpenAPI JSON at `http://localhost:3000/openapi.json`. See
[API reference and local authentication testing](docs/API.md) for GitHub OAuth
setup and a Swagger-based session test.

Publishers can [display a verified Vellum profile](docs/API.md#optional-vellum-publisher-profiles).
An optional [publication issuer](docs/VELLUM.md) can issue a receipt for each new
release with separate consent. The API runs without a wallet.

The [M1 completion evidence](docs/M1_COMPLETION.md) records the end-to-end
publication/retrieval fixture, validation commands, and the M2 verification
boundary.

## Local object storage

The Rust `object_store` crate uses `LocalFileSystem` directly by default. The
server creates `.local/object-storage/` at startup and makes the store available
as router state. No object-storage service, bucket, network endpoint, or storage
credentials are needed for local development.

`OBJECT_STORE_DIR` overrides the folder. Relative paths resolve from the process
working directory: running Cargo from the repository root, as above, keeps data
in the root `.local/` directory. `.env` and `.local/` are ignored by Git.
Avoid launching from `server/` with the default path, which would create a second
storage directory there.

Objects persist across API restarts. M1 exposes namespace-authorized artifact
upload, immutable content-addressed release publication, and public artifact
download/registry-read endpoints. Do not edit stored objects behind the
application's back. The supported S3-compatible backend requires an HTTPS
endpoint.

The planned artifact kinds, exact-byte identity rules, media types, and M1
operational limits are defined in [Artifact Storage Policy](docs/ARTIFACT_STORAGE.md).

## Docker persistence and lifecycle

```sh
docker compose ps
docker compose logs -f postgres redis
docker compose down
```

The `script-registry_postgres-alpine-data` volume survives `docker compose down`.
`docker compose down --volumes` deletes that database; deleting
`.local/object-storage/` deletes local artifacts. Both are destructive resets.

The Alpine configuration uses a new volume rather than reusing the previous
Debian-based PostgreSQL data directory. Any old `script-registry_postgres-data`
volume is left untouched. No database migration or data deletion is performed.

## Optional API container

`server/Dockerfile` remains available for containerized builds. It uses a
multi-stage build: the final Debian slim image contains the server and health
check, without the Rust compiler. Building it still needs temporary compiler
space, but it is not part of the default Compose startup.

```sh
docker build -t script-registry-server ./server
mkdir -p .local/object-storage
docker run --rm --init --name registry-api \
  --user "$(id -u):$(id -g)" \
  --env-file .env \
  -p 127.0.0.1:3000:3000 \
  --mount "type=bind,src=$(pwd)/.local/object-storage,dst=/app/.local/object-storage" \
  script-registry-server
```

The host UID/GID lets the container write to the mounted folder. This command is
for POSIX shells. Without a mount, container-local objects are ephemeral. The
container also needs reachable PostgreSQL and Redis configured through its
environment. The API binds to port `3000`, uses a health check, and handles
SIGTERM for graceful shutdown.

The same image contains the independent verification worker. Launch it with
`--entrypoint worker --no-healthcheck`; the image health check is intentionally
the API-only `GET /health` probe and is not valid for a worker process. The
worker initializes pending migrations, validates the configured network identity,
and then claims verification jobs.

For a build behind a TLS-inspecting proxy, supply a trusted combined CA bundle
as the optional BuildKit secret `proxy_ca`:

```sh
docker build --secret id=proxy_ca,src=/path/to/ca-bundle.pem \
  -t script-registry-server ./server
```

## Validation

```sh
cargo fmt --manifest-path server/Cargo.toml --all -- --check
cargo test --manifest-path server/Cargo.toml --locked
cargo test --manifest-path server/Cargo.toml --locked --features vellum-issuer
cargo build --manifest-path server/Cargo.toml --locked
docker compose config --quiet
```

The M1 schema integration suite requires the dedicated
`script_registry_test` database and resets its `public` schema on each run.
It runs automatically in CI. To run it locally, create that disposable database
inside Compose PostgreSQL, then point `TEST_DATABASE_URL` at it:

```sh
docker compose exec postgres createdb -U registry script_registry_test
TEST_DATABASE_URL=postgres://registry:registry-local-password@localhost:5432/script_registry_test \
TEST_REDIS_URL=redis://127.0.0.1:6380/15 \
  cargo test --manifest-path server/Cargo.toml --test m1_schema --locked
```

Do not set `TEST_DATABASE_URL` to `script_registry`; the test refuses every
database name except `script_registry_test`. `TEST_REDIS_URL` enables the
Redis-backed authentication contract assertions; CI provides both test services.

CI runs formatting, tests, build, and Compose configuration validation on pushes
to `dev` and `master`, and pull requests targeting either branch.

## Branch and release workflow

```text
feature/* or fix/* -> dev -> staging -> master
```

Implement changes on separate feature/fix branches based on `dev`, then merge
reviewed pull requests into `dev`. Promote groups of integrated changes into
`staging` for batch validation, and then into `master` for release. Do not write
features directly on `dev` or skip staging for release promotion.

The remaining M0 setup/documentation work is authorized directly on `dev`.
New feature and fix work follows the separate-branch workflow above.

CI currently runs for pushes and pull requests on `dev` and `master` only;
`staging` is not yet included in its trigger configuration. Validate staging
batches before promoting them.

## Roadmap and release plan

The [confirmed ecosystem release plan](docs/RELEASE_PLAN.md) covers work across
the specification, crates, clients, CLI, registry, examples, and planned Molecule
tooling. Follow progress on the [public project board](https://github.com/orgs/ckb-idl/projects/1)
and review the [project proposal](https://talk.nervos.org/t/dis-ckb-idl-interface-description-language-and-discoverability-for-ckb-scripts/11031).

## Contributing and security

See [CONTRIBUTION.md](CONTRIBUTION.md) for development and pull request guidance,
and [SECURITY.md](SECURITY.md) for vulnerability reporting and trust boundaries.

## License

This project is licensed under the [MIT License](LICENSE). Third-party dependencies
retain their respective licenses.
