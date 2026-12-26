use utoipa::{
    Modify, OpenApi,
    openapi::security::{ApiKey, ApiKeyValue, SecurityScheme},
};

use crate::handlers::{
    artifacts::PublicArtifactResponse,
    auth::{AuthenticatedPublisherResponse, GitHubAuthorizationResponse},
    health::{HealthResponse, ReadyResponse},
    publication::{
        ArtifactResponse, CreateNamespaceRequest, CreatePackageRequest, DeploymentInput,
        DeploymentResponse, GrantPublisherRequest, LegacyInterfaceAttestationRequest,
        LegacyInterfaceAttestationResponse, MembershipResponse, NamespaceResponse, PackageResponse,
        PublishReleaseRequest, RegisterDeploymentRequest, ReleaseArtifactInput, ReleaseResponse,
    },
    read::{
        NamespacePage, PackagePage, PublicArtifactAttachment, PublicDeployment, PublicNamespace,
        PublicPackage, PublicRelease, PublicReleaseDetail, ReleasePage,
    },
    vellum::{SelectVellumProfile, VellumChoices},
};
use crate::{
    error::JsonError,
    read::{
        DeploymentRegistrationState, DeploymentVerificationResponse, PageMetadata,
        VerificationFreshness, VerificationState,
    },
    vellum::VellumProfile,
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
        crate::handlers::artifacts::get_artifact,
        crate::handlers::artifacts::get_artifact_content,
        crate::handlers::auth::complete_github_login,
        crate::handlers::auth::current_publisher,
        crate::handlers::auth::logout,
        crate::handlers::auth::start_github_login,
        crate::handlers::health::health,
        crate::handlers::health::ready,
        crate::handlers::publication::create_namespace,
        crate::handlers::publication::create_package,
        crate::handlers::publication::grant_publisher,
        crate::handlers::publication::revoke_publisher,
        crate::handlers::publication::upload_artifact,
        crate::handlers::publication::publish_release,
        crate::handlers::publication::register_deployment,
        crate::handlers::publication::attest_legacy_interface,
        crate::handlers::read::list_namespaces,
        crate::handlers::read::get_namespace,
        crate::handlers::read::list_packages,
        crate::handlers::read::get_package,
        crate::handlers::read::list_releases,
        crate::handlers::read::get_release_by_version,
        crate::handlers::read::get_release,
        crate::handlers::verification::requeue_job,
        crate::handlers::vellum::choices,
        crate::handlers::vellum::select_profile,
        crate::handlers::vellum::clear_profile,
        crate::handlers::vellum::publisher_profile,
        crate::handlers::vellum::namespace_owner,
        crate::handlers::vellum::release_publisher,
    ),
    components(
        schemas(
            AuthenticatedPublisherResponse,
            PublicArtifactResponse,
            ArtifactResponse,
            CreateNamespaceRequest,
            CreatePackageRequest,
            DeploymentInput,
            DeploymentResponse,
            GrantPublisherRequest,
            GitHubAuthorizationResponse,
            HealthResponse,
            MembershipResponse,
            NamespaceResponse,
            PackageResponse,
            PublishReleaseRequest,
            ReadyResponse,
            ReleaseArtifactInput,
            ReleaseResponse,
            RegisterDeploymentRequest,
            LegacyInterfaceAttestationRequest,
            LegacyInterfaceAttestationResponse,
            NamespacePage,
            PackagePage,
            ReleasePage,
            PublicNamespace,
            SelectVellumProfile,
            VellumChoices,
            VellumProfile,
            PublicPackage,
            PublicRelease,
            PublicReleaseDetail,
            PublicArtifactAttachment,
            PublicDeployment,
            JsonError,
            PageMetadata,
            DeploymentVerificationResponse,
            DeploymentRegistrationState,
            VerificationFreshness,
            VerificationState,
        )
    ),
)]
pub struct ApiDoc;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vellum_picker_requires_session_and_display_routes_are_public() {
        let spec = serde_json::to_value(ApiDoc::openapi()).unwrap();
        let paths = &spec["paths"];
        for method in ["get", "put", "delete"] {
            assert!(paths["/auth/me/vellum"][method]["security"][0]["cookieAuth"].is_array());
        }
        for path in [
            "/publishers/{publisher_id}/vellum",
            "/namespaces/{namespace}/owner/vellum",
            "/releases/{release_id}/publisher/vellum",
        ] {
            let get = &paths[path]["get"];
            assert!(get["security"].is_null());
            assert_eq!(
                get["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/VellumProfile"
            );
        }
        assert!(paths[
            "/namespaces/{namespace}/packages/{package}/releases/{version}/interface-attestation"
        ]["post"]["security"][0]["cookieAuth"]
            .is_array());
    }
}
