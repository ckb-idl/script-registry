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
        attest_legacy_interface, create_namespace, create_package, grant_publisher,
        publish_release, register_deployment, revoke_publisher, upload_artifact,
    },
    handlers::read::{
        get_namespace, get_package, get_release, get_release_by_version, list_namespaces,
        list_packages, list_releases,
    },
    handlers::vellum,
    handlers::verification::requeue_job,
    middleware::{rate_limit, request_id, tracing},
    state::AppState,
};

pub fn build_app(state: AppState) -> HttpResult<Router> {
    let cors = crate::middleware::cors::layer(&state.config)?;

    let profiles = Router::new()
        .route(
            "/auth/me/vellum",
            get(vellum::choices)
                .put(vellum::select_profile)
                .delete(vellum::clear_profile)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/publishers/{publisher_id}/vellum",
            get(vellum::publisher_profile),
        )
        .route(
            "/namespaces/{namespace}/owner/vellum",
            get(vellum::namespace_owner),
        )
        .route(
            "/releases/{release_id}/publisher/vellum",
            get(vellum::release_publisher),
        )
        .layer(axum_middleware::map_response(
            |mut response: axum::response::Response| async move {
                response.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                response
            },
        ));

    let app = Router::new()
        .merge(profiles)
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
            "/namespaces/{namespace}/packages/{package}/releases/{version}/interface-attestation",
            post(attest_legacy_interface),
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
        .route("/verification/jobs/{job_id}/requeue", post(requeue_job))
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
