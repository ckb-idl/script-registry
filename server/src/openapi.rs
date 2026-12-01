use utoipa::{
    Modify, OpenApi,
    openapi::security::{ApiKey, ApiKeyValue, SecurityScheme},
};

use crate::handlers::{
    auth::{AuthenticatedPublisherResponse, GitHubAuthorizationResponse},
    health::{HealthResponse, ReadyResponse},
};

struct CookieAuthAddon;

impl Modify for CookieAuthAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "cookieAuth",
                SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                    "registry_session",
                    "Opaque registry session issued after GitHub OAuth. Browsers send this HttpOnly cookie automatically; do not paste its value into Swagger.",
                ))),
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
    modifiers(&CookieAuthAddon),
    paths(
        crate::handlers::auth::complete_github_login,
        crate::handlers::auth::current_publisher,
        crate::handlers::auth::logout,
        crate::handlers::auth::start_github_login,
        crate::handlers::health::health,
        crate::handlers::health::ready,
    ),
    components(
        schemas(
            AuthenticatedPublisherResponse,
            GitHubAuthorizationResponse,
            HealthResponse,
            ReadyResponse,
        )
    ),
)]
pub struct ApiDoc;
