use axum::http::HeaderValue;
use tower_http::cors::{Any, CorsLayer};

use crate::{
    config::Config,
    error::{AppError, HttpResult},
};

pub fn layer(config: &Config) -> HttpResult<CorsLayer> {
    let base = CorsLayer::new().allow_methods(Any).allow_headers(Any);

    if config.cors_origin == "*" {
        Ok(base.allow_origin(Any))
    } else {
        let origin = config
            .cors_origin
            .parse::<HeaderValue>()
            .map_err(|e| AppError::Config(format!("Invalid CORS_ORIGIN: {e}")))?;

        Ok(base.allow_origin(origin))
    }
}
