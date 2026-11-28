use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, Response},
    middleware as axum_middleware,
    routing::get,
};
use tower_http::trace::TraceLayer;
use tracing::Span;

use crate::{
    error::HttpResult,
    handlers::health::{health, ready},
    middleware::{rate_limit, request_id},
    state::AppState,
};

pub fn build_app(state: AppState) -> HttpResult<Router> {
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(|req: &Request<Body>| {
            tracing::info_span!(
                "http_request",
                method = %req.method(),
                uri = %req.uri(),
            )
        })
        .on_response(|res: &Response<Body>, latency: Duration, _span: &Span| {
            tracing::info!(
                status = res.status().as_u16(),
                latency_ms = latency.as_millis() as u64,
                "request completed"
            );
        });

    let cors = crate::middleware::cors::layer(&state.config)?;

    let app = Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(ready));

    Ok(app
        .layer(axum_middleware::from_fn_with_state(
            state.clone(),
            rate_limit::rate_limit,
        ))
        .layer(cors)
        .layer(trace_layer)
        .layer(axum_middleware::from_fn(request_id::request_id))
        .with_state(state))
}
