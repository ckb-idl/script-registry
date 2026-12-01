use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::cookie::CookieJar;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::{
    auth::oauth::{
        PendingAuthorization, browser_nonce_cookie, browser_nonce_cookie_name,
        expired_browser_nonce_cookie, github_authorization_url, new_browser_nonce,
        store_pending_authorization, take_pending_authorization, validate_return_path,
    },
    auth::publishers::{GitHubOAuthClient, upsert_github_publisher},
    auth::session::{
        SESSION_COOKIE_NAME, create_session, delete_session, expired_session_cookie, session_cookie,
    },
    error::HttpResult,
    state::AppState,
};

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct GitHubLoginQuery {
    /// The approved registry path to return to after the callback.
    pub return_to: Option<String>,
    /// `redirect` is the browser default. `json` lets API clients open the
    /// generated GitHub URL themselves.
    pub response_mode: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct GitHubCallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GitHubAuthorizationResponse {
    pub authorization_url: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AuthenticatedPublisherResponse {
    pub publisher_id: Uuid,
    pub display_name: String,
    pub github_login: String,
    pub avatar_url: Option<String>,
}

#[utoipa::path(
    get,
    path = "/auth/github",
    params(GitHubLoginQuery),
    responses(
        (status = 200, description = "Returns a GitHub authorization URL for API clients", body = GitHubAuthorizationResponse),
        (status = 307, description = "Redirects browsers to GitHub OAuth authorization")
    )
)]
pub async fn start_github_login(
    State(state): State<AppState>,
    Query(query): Query<GitHubLoginQuery>,
) -> HttpResult<Response> {
    let return_path = validate_return_path(query.return_to.as_deref())?;
    let browser_nonce = new_browser_nonce();
    let authorization = PendingAuthorization::new(return_path, browser_nonce.clone());
    let redirect_url = github_authorization_url(
        &state.config.github_oauth_client_id,
        &state.config.github_oauth_callback_url,
        &authorization,
    )?;

    let mut redis = state.redis.clone();
    store_pending_authorization(&mut redis, &authorization).await?;

    let mut response = match query.response_mode.as_deref().unwrap_or("redirect") {
        "redirect" => Redirect::temporary(&redirect_url).into_response(),
        "json" => Json(GitHubAuthorizationResponse {
            authorization_url: redirect_url,
        })
        .into_response(),
        _ => Err(crate::error::AppError::BadRequest(
            "response_mode must be 'redirect' or 'json'".to_string(),
        ))?,
    };
    let nonce_cookie =
        browser_nonce_cookie(&authorization.state, browser_nonce, state.config.node_env);
    response.headers_mut().append(
        axum::http::header::SET_COOKIE,
        nonce_cookie
            .to_string()
            .parse()
            .expect("OAuth nonce cookie serializes as a valid header"),
    );
    Ok(response)
}

#[utoipa::path(
    get,
    path = "/auth/github/callback",
    params(GitHubCallbackQuery),
    responses(
        (status = 307, description = "Sets the registry session and redirects to the approved path"),
        (status = 400, description = "OAuth callback was invalid"),
        (status = 401, description = "GitHub OAuth authorization could not be completed"),
        (status = 403, description = "Publisher is disabled")
    )
)]
pub async fn complete_github_login(
    State(state): State<AppState>,
    Query(query): Query<GitHubCallbackQuery>,
    jar: CookieJar,
) -> HttpResult<Response> {
    if query.error.is_some() {
        return Err(crate::error::AppError::BadRequest(
            "GitHub OAuth authorization was denied".to_string(),
        ));
    }
    let code = query
        .code
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crate::error::AppError::BadRequest("OAuth code is required".to_string()))?;
    let callback_state = query
        .state
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crate::error::AppError::BadRequest("OAuth state is required".to_string()))?;
    let nonce_cookie_name = browser_nonce_cookie_name(&callback_state);
    let browser_nonce = jar
        .get(&nonce_cookie_name)
        .map(|cookie| cookie.value())
        .ok_or_else(|| {
            crate::error::AppError::BadRequest("OAuth browser nonce is required".to_string())
        })?;

    let mut redis = state.redis.clone();
    let authorization = take_pending_authorization(&mut redis, &callback_state, browser_nonce)
        .await?
        .ok_or_else(|| {
            crate::error::AppError::BadRequest("OAuth state is invalid or expired".to_string())
        })?;
    let return_path = validate_return_path(Some(&authorization.return_path))?;
    let github = GitHubOAuthClient::from_config(&state.config)
        .resolve_identity(&code, &authorization.code_verifier)
        .await?;
    let account = upsert_github_publisher(&state.db, github).await?;
    if !account.status.is_active() {
        return Err(crate::error::AppError::Forbidden(
            "publisher account is disabled".to_string(),
        ));
    }

    let session_id = create_session(&mut redis, account.publisher_id).await?;
    let mut response = Redirect::temporary(&return_path).into_response();
    let cookie = session_cookie(session_id, state.config.node_env);
    response.headers_mut().append(
        axum::http::header::SET_COOKIE,
        cookie
            .to_string()
            .parse()
            .expect("session cookie serializes as a valid header"),
    );
    let nonce_cookie = expired_browser_nonce_cookie(&callback_state, state.config.node_env);
    response.headers_mut().append(
        axum::http::header::SET_COOKIE,
        nonce_cookie
            .to_string()
            .parse()
            .expect("expired OAuth nonce cookie serializes as a valid header"),
    );
    Ok(response)
}

#[utoipa::path(
    post,
    path = "/auth/logout",
    responses((status = 204, description = "Deletes the current registry session"))
)]
pub async fn logout(State(state): State<AppState>, jar: CookieJar) -> HttpResult<Response> {
    if let Some(cookie) = jar.get(SESSION_COOKIE_NAME) {
        let mut redis = state.redis.clone();
        delete_session(&mut redis, cookie.value()).await?;
    }

    let mut response = StatusCode::NO_CONTENT.into_response();
    let cookie = expired_session_cookie(state.config.node_env);
    response.headers_mut().append(
        axum::http::header::SET_COOKIE,
        cookie
            .to_string()
            .parse()
            .expect("expired session cookie serializes as a valid header"),
    );
    Ok(response)
}

#[utoipa::path(
    get,
    path = "/auth/me",
    security(("cookieAuth" = [])),
    responses(
        (status = 200, description = "Current authenticated publisher", body = AuthenticatedPublisherResponse),
        (status = 401, description = "Session is missing, invalid, or expired"),
        (status = 403, description = "Publisher is disabled")
    )
)]
pub async fn current_publisher(
    State(state): State<AppState>,
    publisher: crate::auth::AuthenticatedPublisher,
) -> HttpResult<Json<AuthenticatedPublisherResponse>> {
    let row = sqlx::query_as::<_, AuthenticatedPublisherRow>(
        "SELECT publishers.display_name, publisher_identities.provider_login AS github_login, \
         publisher_identities.avatar_url \
         FROM publishers \
         INNER JOIN publisher_identities ON publisher_identities.publisher_id = publishers.id \
         WHERE publishers.id = $1 AND publisher_identities.provider = 'github'",
    )
    .bind(publisher.publisher_id)
    .fetch_optional(&state.db)
    .await
    .map_err(crate::error::AppError::from)?
    .ok_or_else(|| {
        crate::error::AppError::Unauthorized("session is invalid or expired".to_string())
    })?;

    Ok(Json(AuthenticatedPublisherResponse {
        publisher_id: publisher.publisher_id,
        display_name: row.display_name,
        github_login: row.github_login,
        avatar_url: row.avatar_url,
    }))
}

#[derive(FromRow)]
struct AuthenticatedPublisherRow {
    display_name: String,
    github_login: String,
    avatar_url: Option<String>,
}
