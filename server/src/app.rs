use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware as axum_middleware,
    routing::{delete, get, post},
};

#[cfg(feature = "swagger-ui")]
use crate::openapi::ApiDoc;
#[cfg(feature = "swagger-ui")]
use utoipa::OpenApi;
#[cfg(feature = "swagger-ui")]
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    artifacts::ArtifactLimits,
    error::HttpResult,
    handlers::artifacts::{get_artifact, get_artifact_content},
    handlers::auth::{complete_github_login, current_publisher, logout, start_github_login},
    handlers::health::{health, ready},
    handlers::publication::{
        create_namespace, create_package, grant_publisher, publish_release, register_deployment,
        revoke_publisher, upload_artifact,
    },
    handlers::read::{
        get_namespace, get_package, get_release, get_release_by_version, list_namespaces,
        list_packages, list_releases,
    },
    middleware::{rate_limit, request_id, tracing},
    state::AppState,
};

pub fn build_app(state: AppState) -> HttpResult<Router> {
    let cors = crate::middleware::cors::layer(&state.config)?;

    let app = Router::new()
        .route("/artifacts/{sha256}", get(get_artifact))
        .route("/artifacts/{sha256}/content", get(get_artifact_content))
        .route("/namespaces", get(list_namespaces).post(create_namespace))
        .route("/namespaces/{namespace}", get(get_namespace))
        .route(
            "/namespaces/{namespace}/packages",
            get(list_packages).post(create_package),
        )
        .route(
            "/namespaces/{namespace}/packages/{package}",
            get(get_package),
        )
        .route(
            "/namespaces/{namespace}/packages/{package}/releases",
            get(list_releases).post(publish_release),
        )
        .route(
            "/namespaces/{namespace}/packages/{package}/releases/{version}/deployments",
            post(register_deployment),
        )
        .route(
            "/namespaces/{namespace}/packages/{package}/releases/{version}",
            get(get_release_by_version),
        )
        .route("/releases/{release_id}", get(get_release))
        .route("/auth/github", get(start_github_login))
        .route("/auth/github/callback", get(complete_github_login))
        .route("/auth/me", get(current_publisher))
        .route("/auth/logout", post(logout))
        .route("/namespaces/{namespace}/members", post(grant_publisher))
        .route(
            "/namespaces/{namespace}/members/{publisher_id}",
            delete(revoke_publisher),
        )
        .route(
            "/namespaces/{namespace}/artifacts",
            post(upload_artifact).layer(DefaultBodyLimit::max(ArtifactLimits::default().request)),
        )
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
