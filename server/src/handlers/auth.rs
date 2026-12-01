use axum::{
    extract::{Query, State},
    response::Redirect,
};
use serde::Deserialize;

use crate::{
    auth::oauth::{
        PendingAuthorization, github_authorization_url, store_pending_authorization,
        validate_return_path,
    },
    error::HttpResult,
    state::AppState,
};

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct GitHubLoginQuery {
    /// The approved registry path to return to after the callback.
    pub return_to: Option<String>,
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
