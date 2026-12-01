use axum::{
    Router, middleware as axum_middleware,
    routing::{get, post},
};

#[cfg(feature = "swagger-ui")]
use crate::openapi::ApiDoc;
#[cfg(feature = "swagger-ui")]
use utoipa::OpenApi;
#[cfg(feature = "swagger-ui")]
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    error::HttpResult,
    handlers::auth::{complete_github_login, current_publisher, logout, start_github_login},
    handlers::health::{health, ready},
    middleware::{rate_limit, request_id, tracing},
    state::AppState,
};

pub fn build_app(state: AppState) -> HttpResult<Router> {
    let cors = crate::middleware::cors::layer(&state.config)?;

    let app = Router::new()
        .route("/auth/github", get(start_github_login))
        .route("/auth/github/callback", get(complete_github_login))
        .route("/auth/me", get(current_publisher))
        .route("/auth/logout", post(logout))
        .route("/health", get(health))
        .route("/health/ready", get(ready));

    #[cfg(feature = "swagger-ui")]
    let app = app.merge(SwaggerUi::new("/api-docs").url("/openapi.json", ApiDoc::openapi()));

    let app = app
        .layer(axum_middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit,
        ))
        .layer(cors);
    let app = tracing::apply::<AppState>(app);

    Ok(app
        .layer(axum_middleware::from_fn(request_id::request_id))
        .with_state(state))
}
