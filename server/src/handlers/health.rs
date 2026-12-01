use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use object_store::ObjectStore;
use redis::{AsyncCommands, aio::ConnectionManager};
use serde::Serialize;
use sqlx::PgPool;

use crate::state::AppState;
use futures_util::StreamExt;

const READINESS_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ReadyResponse {
    pub status: String,
    pub checks: HashMap<String, String>,
}

#[utoipa::path(
    get,
    path = "/health",
    responses(
        (status = 200, description = "Liveness check", body = HealthResponse)
    )
)]
pub async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: state.config.app_version.clone(),
    })
}

#[utoipa::path(
    get,
    path = "/health/ready",
    responses(
        (status = 200, description = "All dependencies are ready", body = ReadyResponse),
        (status = 503, description = "One or more dependencies are unavailable", body = ReadyResponse)
    )
)]
pub async fn ready(State(state): State<AppState>) -> Response {
    let (db, redis, storage) = tokio::join!(
        check_with_timeout("database", check_database(&state.db)),
        check_with_timeout("redis", check_redis(&state.redis)),
        check_with_timeout("storage", check_storage(&state.storage)),
    );

    let checks = HashMap::from([
        ("database".to_string(), db),
        ("redis".to_string(), redis),
        ("storage".to_string(), storage),
        // ("ai_provider".to_string(), ai_provider),
    ]);

    let healthy = checks.values().all(|v| v == "ok");

    let body = ReadyResponse {
        status: if healthy {
            "ready".to_string()
        } else {
            "not_ready".to_string()
        },
        checks,
    };

    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (status, Json(body)).into_response()
}

async fn check_with_timeout<F>(name: &'static str, check: F) -> String
where
    F: Future<Output = String>,
{
    match tokio::time::timeout(READINESS_CHECK_TIMEOUT, check).await {
        Ok(status) => status,
        Err(_) => {
            tracing::warn!(
                dependency = name,
                timeout_secs = READINESS_CHECK_TIMEOUT.as_secs(),
                "readiness check timed out"
            );
            "timeout".to_string()
        }
    }
}

async fn check_database(pool: &PgPool) -> String {
    match sqlx::query("SELECT 1").execute(pool).await {
        Ok(_) => "ok".to_string(),
        Err(err) => {
            tracing::warn!(%err, "database readiness check failed");
            "unreachable".to_string()
        }
    }
}

async fn check_redis(redis: &ConnectionManager) -> String {
    let mut connection = redis.clone();

    match connection.ping::<String>().await {
        Ok(_) => "ok".to_string(),
        Err(err) => {
            tracing::warn!(%err, "redis readiness check failed");
            "unreachable".to_string()
        }
    }
}

async fn check_storage(storage: &Arc<dyn ObjectStore>) -> String {
    match storage.list(None).next().await {
        Some(Ok(_)) | None => "ok".to_string(),
        Some(Err(err)) => {
            tracing::warn!(%err, "Storage readiness check failed");
            "unreachable".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[tokio::test]
    async fn readiness_timeout_is_reported() {
        let result = super::check_with_timeout("test", async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            "ok".to_string()
        })
        .await;

        assert_eq!(result, "timeout");
    }
}
