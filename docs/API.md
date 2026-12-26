# API reference and local authentication testing

The [M2 publication lifecycle plan](M2_PUBLICATION_LIFECYCLE.md) records the
publication lifecycle. Releases require one executable artifact, while deployment
references are optional. Deployment registration is available to namespace
publishers and owners; verification projections are public reads of registry
evidence and do not grant mutation authority. The independent worker loop is
implemented as a separate process; live testnet observation remains follow-up
evidence work.

## Generated API documentation

The registry publishes its generic API contract in two forms:

- Interactive Swagger UI: `http://localhost:3000/api-docs/`
- OpenAPI JSON: `http://localhost:3000/openapi.json`

Swagger is generated from the Axum handlers. The OpenAPI JSON is the stable
machine-readable reference for clients and tooling. It covers health,
authentication, optional Vellum profiles, publication, public namespace/package/release
resolution, and artifact retrieval. Public read routes are available at the documented
`GET /namespaces`, package, release, and artifact paths in Swagger.

## Local GitHub OAuth setup

1. Create a GitHub OAuth App for local development.
2. Set its authorization callback URL exactly to
   `http://localhost:3000/auth/github/callback`.
3. Copy `.env.example` to `.env` and set:

   ```dotenv
   GITHUB_OAUTH_CLIENT_ID=your-client-id
   GITHUB_OAUTH_CLIENT_SECRET=your-client-secret
   GITHUB_OAUTH_CALLBACK_URL=http://localhost:3000/auth/github/callback
   ```

4. Start PostgreSQL and Redis, then start the server:

   ```sh
   docker compose up -d --wait
   cargo run --manifest-path server/Cargo.toml --locked
   ```

   If host port `5432` is already occupied, choose an unused Compose port and
   make the server match it:

   ```sh
   POSTGRES_PORT=5433 docker compose up -d --wait
   # Set DATABASE_PORT=5433 in .env before starting Cargo.
   ```

The local callback, Swagger UI, and API must use the same browser origin:
`http://localhost:3000`. Do not put OAuth client secrets in Swagger, browser
storage, request payloads, or source control.

## Manual authentication test with Swagger

1. Open `http://localhost:3000/api-docs/` in your browser.
2. Expand `GET /auth/github`, click **Try it out**, set `response_mode` to
   `json`, then click **Execute**.
3. Copy `authorization_url` from the response and open it in the same browser.
4. Complete GitHub authorization. The callback creates or refreshes the
   publisher identity, checks the short-lived browser nonce set at login start,
   sets an HttpOnly `registry_session` cookie, and returns to Swagger.
5. In Swagger, execute `GET /auth/me`. A `200` response containing your
   publisher UUID, display name, and GitHub profile fields confirms the session
   is active. The browser sends the HttpOnly cookie automatically; do not use
   Swagger's **Authorize** dialog or attempt to copy the cookie value.
6. Execute `POST /auth/logout`, then run `GET /auth/me` again. It must return
   `401`.

Useful negative checks:

- Execute `GET /auth/me` before login: expect `401`.
- Set `return_to` to an external URL on `GET /auth/github`: expect `400`.
- Reopen a previously used `authorization_url` after its callback completes:
  expect `400` because OAuth state is one-time use.

## Authentication boundary

Public endpoints include health, OpenAPI, Swagger, and OAuth initiation and
callback. `GET /auth/me` and every publication mutation require the browser
session. Namespace owners may publish and manage membership; namespace
publishers may publish but cannot manage membership. Verification projections
are public reads and do not grant publication or membership permissions.

## Optional Vellum publisher profiles

After GitHub sign-in, let a publisher choose whether to display a Vellum DID
and its reputation. The registry uses the numeric GitHub ID stored by OAuth.
The picker and public profile refreshes send that ID to
[Vellum](https://usevellum.xyz) for a public lookup. The request never
includes registry cookies or GitHub tokens.

1. Call `GET /auth/me/vellum` with the registry session. The result contains
   `selected_did` (initially `null`), `matches`, `publication_claims_available`
   and `issue_publication_claims`. If the list is empty, offer
   [GitHub verification](https://dashboard.usevellum.xyz/verify).
2. Ask the publisher to confirm one DID, even for a single match. Explain
   that the profile will be public on their namespaces and releases.
   For display only, send the chosen DID to `PUT /auth/me/vellum`, for example
   `{"did":"did:ckb:ceirceirceirceirceirceirceirceir"}`. The server repeats
   the lookup and rejects an unlisted DID with `422`.
3. Use `DELETE /auth/me/vellum` to remove the selection. This returns `204`
   and works while Vellum is offline. It also withdraws publication consent.

When `publication_claims_available` is true, offer a **separate unchecked
choice** to issue permanent public receipts for future releases. Explain that
these link the publisher’s DID with the package, version, release UUID and
publication time. To enable it, send both fields to `PUT /auth/me/vellum`.

```json
{
  "did": "did:ckb:ceirceirceirceirceirceirceirceir",
  "issue_publication_claims": true
}
```

The PUT response remains the selected public profile. GET returns the saved
choice. PUT with false or an omitted flag disables future issuance. Enabling
it on a disabled server returns `409`. Unlinking or selecting another DID cancels
unsent work. Already broadcast transactions cannot be recalled. Publication
returns the ordinary `201` before issuance. See [worker setup](VELLUM.md).

Fetch the profile separately from a registry listing. The same publisher
can own a namespace and publish in someone else's namespace.

| Public endpoint | Whose profile appears |
| --- | --- |
| `GET /publishers/{publisher_id}/vellum` | The selected publisher |
| `GET /namespaces/{namespace}/owner/vellum` | The current namespace owner |
| `GET /releases/{release_id}/publisher/vellum` | The publisher recorded on that release |

A successful public lookup returns only the confirmed profile.

```json
{
  "did": "did:ckb:ceirceirceirceirceirceirceirceir",
  "profile_url": "https://usevellum.xyz/profile/did%3Ackb%3Aceirceirceirceirceirceirceirceir",
  "reputation": 160,
  "verified_at": 1797999990,
  "evaluated_at": 1798000000,
  "policy_version": "vellum.reputation.v9",
  "network": "ckb_testnet"
}
```

`reputation` is the DID's overall score out of 1,000. Both timestamps are
Unix seconds. Vellum checked GitHub account control at `verified_at` and
evaluated the score at `evaluated_at`. The registry trusts Vellum's public
lookup for display and rechecks the binding before issuing a receipt. A match does not prove current DID control, script
authorship or safety. Registry permissions, verification results and
reputation scoring are unchanged.

Migration `0006` stores the selected DID on the GitHub identity. Every public
read checks the exact selection against Vellum, whose index can lag by a
minute plus chain indexing time. Hide the profile on `404` (no current public
match), `502` (invalid or stale response), or `503` (unavailable). Keep the
listing usable. A missing match never selects another DID. On `409` during
selection, refresh the picker. Every successful PUT or DELETE invalidates
older PUT requests waiting for a lookup, even if the selected DID remains
the same or was already unset. A session must map to exactly one GitHub
identity to select a profile.

## M1 publication API

| Endpoint | Required role | Result |
| --- | --- | --- |
| `POST /namespaces` | Authenticated publisher | Creates a namespace and makes the caller its owner. |
| `POST /namespaces/{namespace}/members` | Owner | Grants publisher membership. |
| `DELETE /namespaces/{namespace}/members/{publisher_id}` | Owner | Revokes publisher membership; owners cannot be revoked through this route. |
| `POST /namespaces/{namespace}/packages` | Owner or publisher | Creates a package coordinate. |
| `POST /namespaces/{namespace}/artifacts` | Owner or publisher | Stores one validated, content-addressed raw artifact. |
| `POST /namespaces/{namespace}/packages/{package}/releases` | Owner or publisher | Atomically publishes an immutable release with one executable, optional IDL/other attachments, and optional deployment declarations. |
| `POST /namespaces/{namespace}/packages/{package}/releases/{version}/deployments` | Authenticated publisher | Registers a publisher or community deployment claim for an existing release; exact replays return `200`. |
| `POST /namespaces/{namespace}/packages/{package}/releases/{version}/interface-attestation` | Owner or publisher | Records an explicit publisher attestation for the release's attached IDL when the executable has no cryptographic Binding Trailer; exact replays return `200`. |
| `POST /verification/jobs/{job_id}/requeue` | Namespace owner | Audited recovery of a dead-letter verification job; returns `204` and resets its failure budget. |
| `GET /artifacts/{sha256}` | Public | Resolves immutable artifact metadata. |
| `GET /artifacts/{sha256}/content` | Public | Downloads exact verified artifact bytes. |

All request and response schemas are available directly in Swagger. A mutation
requires the same browser session established in the authentication walkthrough.
Deployment registrations return `registration_kind` as `publisher` for a namespace
member or `community` for another authenticated publisher. Registration records
are publisher/community declarations; they are not themselves chain verification
results. Public release reads expose a separate `deployment_registration` field
(`none` or `registered`) and each deployment exposes independent inclusion,
identity, liveness, and optional IDL-binding states. These states are derived
from the latest immutable registry evidence claims, not from a package-wide
verified flag.

Each deployment verification response also includes `observed_at_unix_secs`,
`checked_at_unix_secs`, and `freshness`. Freshness is calculated from the age
of the latest claim evidence independently of that claim's status: a recent RPC
failure may therefore be `unavailable` with `freshness: fresh`, while expired
evidence is reported as `stale` (or `unknown` when no usable check time exists).
A deployment with no evidence remains `pending`, and a stale historical
success is never presented as a current verified status. `idl_binding` is
`not_applicable` when the release has no IDL and remains pending until the M2
IDL-binding verifier records evidence. A release-level
`legacy_interface_attestation` value of `publisher_attested` is separate from
`idl_binding: verified`: it records an authenticated publisher statement and
does not prove that deployed executable bytes commit to the IDL.

The interface-attestation request body is:

```json
{ "idl_sha256": "0x<sha256-of-the-release-idl>" }
```

The Registry verifies that the digest is the release's immutable IDL attachment
before recording the publisher-issued claim. It does not upgrade that claim to
cryptographic binding.

Artifact content responses use the stored media type, an ETag equal to the
digest, and `Content-Disposition: attachment`. The server verifies database
metadata, byte length, and digest before returning content; missing artifacts
return `404`, while unavailable or corrupt storage returns `503`.

### Rate and resource limits

Limits are enforced per client in one-minute Redis windows. Initial M1 limits
are intentionally conservative:

| Category | Limit per minute |
| --- | ---: |
| OAuth and session routes | 20 |
| Namespace/package/release mutations | 30 |
| Artifact uploads | 10 |
| Other non-health routes | 100 |

Artifact uploads also have the route-level whole-request limit and the
kind-specific limits defined in the [Artifact Storage Policy](ARTIFACT_STORAGE.md).
A rate-limited request receives `429` and a retry-after value.

### Local demonstration

Repeat authentication-test steps 1–5 above, then stop before the logout request.
Keep Swagger open in that same browser; it will include the HttpOnly session
cookie automatically for the publication requests below.

1. Register a local-only network declaration. The registry records a publisher's
   declaration; chain verification only becomes visible after a verifier records
   evidence for that deployment.

   ```sh
   docker compose exec postgres psql -U registry -d script_registry -c \
     "INSERT INTO networks (slug, display_name, genesis_hash)
      VALUES ('demo_net', 'Local demonstration network', decode(repeat('00', 32), 'hex'))"
   ```

2. In Swagger, execute `POST /namespaces` with:

   ```json
   {
     "name": "demo_registry",
     "title": "Demo Registry Namespace",
     "description": "Local M1 publication walkthrough"
   }
   ```

   Expect `201`. The authenticated caller is now the namespace owner.

3. Execute `POST /namespaces/demo_registry/packages` with:

   ```json
   {
     "name": "demo_lock",
     "title": "Demo Lock",
     "summary": "A local publication example"
   }
   ```

   Expect `201`.

4. Execute `POST /namespaces/demo_registry/artifacts` for the release executable.

   Set `Content-Type: application/octet-stream`, set `X-Artifact-Kind: executable`,
   and submit a small raw body such as `local publication executable`. The
   `X-Artifact-SHA256` header is optional for this demonstration. Copy the
   returned `sha256` value; it is the exact digest to attach to the release.

   Artifact kind/media-type pairs and fixed M1 byte limits are defined in the
   [Artifact Storage Policy](ARTIFACT_STORAGE.md).

5. Execute `POST /namespaces/demo_registry/packages/demo_lock/releases`,
   replacing `<executable-sha256>` with the response from the previous step:

   ```json
   {
     "version": "1.0.0",
     "summary": "First local release",
     "metadata": {},
     "artifacts": [
       {
         "sha256": "<executable-sha256>",
         "role": "executable",
         "filename": "demo_lock"
       }
     ]
   }
   ```

   Expect `201`. This is deliberately a valid release without an IDL.

6. Execute the same release request again. Expect `409`: a package/version is
   unique and published releases are immutable.

### Publication constraints and M1 boundary

- Namespace and package names must match `^[a-z][a-z0-9_]{0,63}$`.
- Release versions use semantic versioning.
- Deployment hashes and artifact digests are `0x`-prefixed, exact 32-byte hex
  values. Artifact digests specifically use SHA-256; deployment code hashes use
  the CKB selector's hash convention and are kept distinct from SHA-256.
- A release must include exactly one executable attachment. Deployment
  declarations are optional; an IDL and binding manifest are optional too.
- A release without deployments is labeled as having no deployment registered;
  it does not create chain-verification work. Deployment registration after
  publication creates an immutable deployment declaration; it does not itself
  prove inclusion, executable identity, confirmations, or liveness.
- `idl` and `binding_manifest` attachments must reference the matching,
  RFC 8785-canonicalized stored artifact. The database enforces this.
- Public reads expose registration separately from verification. Verification
  evidence includes transaction inclusion, confirmations, executable identity,
  liveness, observation timestamps, and freshness. Registration alone never
  implies any of those results.
- Public namespace, package, release, artifact metadata, and exact-content
  retrieval endpoints are available without authentication. Their pagination
  and response schemas are documented in Swagger.
