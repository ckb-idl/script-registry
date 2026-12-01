//! Opaque registry sessions backed by Redis.

use axum::{extract::FromRequestParts, http::request::Parts};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use redis::{AsyncCommands, aio::ConnectionManager};
use serde::{Deserialize, Serialize};
use time::Duration;
use uuid::Uuid;

use crate::{
    auth::AuthenticatedPublisher,
    config::NodeEnv,
    error::{AppError, HttpResult},
    state::AppState,
};

pub const SESSION_COOKIE_NAME: &str = "registry_session";
const SESSION_TTL_SECONDS: u64 = 28_800;

#[derive(Debug, Serialize, Deserialize)]
struct StoredSession {
    publisher_id: Uuid,
}

pub async fn create_session(
    redis: &mut ConnectionManager,
    publisher_id: Uuid,
) -> HttpResult<String> {
    let session_id = random_session_id();
    let value = serde_json::to_string(&StoredSession { publisher_id })
        .map_err(|error| AppError::InternalServerError(format!("serialize session: {error}")))?;

    redis
        .set_ex::<_, _, ()>(session_key(&session_id), value, SESSION_TTL_SECONDS)
        .await
        .map_err(AppError::from)?;
    Ok(session_id)
}

pub async fn delete_session(redis: &mut ConnectionManager, session_id: &str) -> HttpResult<()> {
    redis
        .del::<_, ()>(session_key(session_id))
        .await
        .map_err(AppError::from)
}

pub fn session_cookie(session_id: String, node_env: NodeEnv) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE_NAME, session_id))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(node_env.is_production())
        .path("/")
        .max_age(Duration::seconds(SESSION_TTL_SECONDS as i64))
        .build()
}

pub fn expired_session_cookie(node_env: NodeEnv) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE_NAME, ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(node_env.is_production())
        .path("/")
        .max_age(Duration::ZERO)
        .build()
}

impl FromRequestParts<AppState> for AuthenticatedPublisher {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let jar = CookieJar::from_headers(&parts.headers);
        let session_id = jar
            .get(SESSION_COOKIE_NAME)
            .map(|cookie| cookie.value())
            .ok_or_else(|| AppError::Unauthorized("authentication is required".to_string()))?;

        let mut redis = state.redis.clone();
        let value: Option<String> = redis
            .get(session_key(session_id))
            .await
            .map_err(AppError::from)?;
        let Some(value) = value else {
            return Err(AppError::Unauthorized(
                "session is invalid or expired".to_string(),
            ));
        };
        let stored = serde_json::from_str::<StoredSession>(&value)
            .map_err(|_| AppError::Unauthorized("session is invalid or expired".to_string()))?;

        let active: Option<bool> = sqlx::query_scalar(
            "SELECT status = 'active'::publisher_status FROM publishers WHERE id = $1",
        )
        .bind(stored.publisher_id)
        .fetch_optional(&state.db)
        .await
        .map_err(AppError::from)?;
        if active != Some(true) {
            delete_session(&mut redis, session_id).await?;
            return Err(AppError::Forbidden(
                "publisher account is disabled".to_string(),
            ));
        }

        Ok(Self {
            publisher_id: stored.publisher_id,
        })
    }
}

fn session_key(session_id: &str) -> String {
    format!("script-registry:session:{session_id}")
}

fn random_session_id() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use axum_extra::extract::cookie::SameSite;

    use super::{SESSION_COOKIE_NAME, expired_session_cookie, session_cookie};
    use crate::config::NodeEnv;

    #[test]
    fn browser_session_cookie_is_http_only_and_same_site_lax() {
        let cookie = session_cookie("a".repeat(64), NodeEnv::Production);

        assert_eq!(cookie.name(), SESSION_COOKIE_NAME);
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
        assert!(cookie.secure().expect("production secure flag"));
    }

    #[test]
    fn expired_cookie_has_the_same_scope_as_the_session_cookie() {
        let cookie = expired_session_cookie(NodeEnv::Development);

        assert_eq!(cookie.name(), SESSION_COOKIE_NAME);
        assert_eq!(cookie.path(), Some("/"));
        assert!(!cookie.secure().expect("development secure flag"));
    }
}
