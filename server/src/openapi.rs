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
        DeploymentResponse, GrantPublisherRequest, MembershipResponse, NamespaceResponse,
        PackageResponse, PublishReleaseRequest, RegisterDeploymentRequest, ReleaseArtifactInput,
        ReleaseResponse,
    },
    read::{
        NamespacePage, PackagePage, PublicArtifactAttachment, PublicDeployment, PublicNamespace,
        PublicPackage, PublicRelease, PublicReleaseDetail, ReleasePage,
    },
};
use crate::{
    error::JsonError,
    read::{
        DeploymentRegistrationState, DeploymentVerificationResponse, PageMetadata,
        VerificationFreshness, VerificationState,
    },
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
        crate::handlers::read::list_namespaces,
        crate::handlers::read::get_namespace,
        crate::handlers::read::list_packages,
        crate::handlers::read::get_package,
        crate::handlers::read::list_releases,
        crate::handlers::read::get_release_by_version,
        crate::handlers::read::get_release,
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
            NamespacePage,
            PackagePage,
            ReleasePage,
            PublicNamespace,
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
