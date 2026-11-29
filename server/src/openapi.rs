use utoipa::{
    Modify, OpenApi,
    openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme},
};

use crate::handlers::health::{HealthResponse, ReadyResponse};

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearerAuth",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .bearer_format("JWT")
                        .build(),
                ),
            );
        }
    }
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Script Registry API",
        version = env!("CARGO_PKG_VERSION")
    ),
    modifiers(&SecurityAddon),
    paths(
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
