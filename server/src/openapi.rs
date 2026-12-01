use utoipa::OpenApi;

use crate::handlers::health::{HealthResponse, ReadyResponse};

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Script Registry API",
        version = env!("CARGO_PKG_VERSION")
    ),
    paths(
        crate::handlers::auth::complete_github_login,
        crate::handlers::auth::logout,
        crate::handlers::auth::start_github_login,
        crate::handlers::health::health,
        crate::handlers::health::ready,
    ),
    components(
        schemas(
            HealthResponse,
            ReadyResponse,
        )
    ),
)]
pub struct ApiDoc;
