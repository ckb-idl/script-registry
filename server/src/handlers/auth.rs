use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use axum_extra::extract::cookie::CookieJar;
use serde::Deserialize;

use crate::{
    auth::oauth::{
        PendingAuthorization, github_authorization_url, store_pending_authorization,
        take_pending_authorization, validate_return_path,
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
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct GitHubCallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

#[utoipa::path(
    get,
    path = "/auth/github",
    params(GitHubLoginQuery),
    responses(
        (status = 307, description = "Redirects to GitHub OAuth authorization")
    )
)]
pub async fn start_github_login(
    State(state): State<AppState>,
    Query(query): Query<GitHubLoginQuery>,
) -> HttpResult<Redirect> {
    let return_path = validate_return_path(query.return_to.as_deref())?;
    let authorization = PendingAuthorization::new(return_path);
    let redirect_url = github_authorization_url(
        &state.config.github_oauth_client_id,
        &state.config.github_oauth_callback_url,
        &authorization,
    )?;

    let mut redis = state.redis.clone();
    store_pending_authorization(&mut redis, &authorization).await?;

    Ok(Redirect::temporary(&redirect_url))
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

    let mut redis = state.redis.clone();
    let authorization = take_pending_authorization(&mut redis, &callback_state)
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
