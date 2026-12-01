# API reference and local authentication testing

## Generated API documentation

The registry publishes its generic API contract in two forms:

- Interactive Swagger UI: `http://localhost:3000/api-docs/`
- OpenAPI JSON: `http://localhost:3000/openapi.json`

Swagger is generated from the Axum handlers. The OpenAPI JSON is the stable
machine-readable reference for clients and tooling. It currently covers health
and authentication endpoints; namespace and release publication endpoints are
added with issue #10.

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
callback. `GET /auth/me` requires the browser session. Future namespace,
package, artifact, and release mutation endpoints will require the same session
and namespace authorization checks.
