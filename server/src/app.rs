use axum::{Router, middleware as axum_middleware, routing::get};

use crate::{
    error::HttpResult,
    handlers::health::{health, ready},
    middleware::{rate_limit, request_id, tracing},
    state::AppState,
};

pub fn build_app(state: AppState) -> HttpResult<Router> {
    let cors = crate::middleware::cors::layer(&state.config)?;

    let app = Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(ready));
    let app = tracing::apply::<AppState>(app);

    Ok(app
        .layer(axum_middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit,
        ))
        .layer(cors)
        .layer(axum_middleware::from_fn(request_id::request_id))
        .with_state(state))
}
