use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use ckb_idl_cli::{
    hash::{ckb_data_hash, hex_prefixed},
    manifest::BindingManifest,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    artifacts::{
        ArtifactError, ArtifactInput, ArtifactKind, ArtifactLimits, ArtifactRecord, ArtifactService,
    },
    auth::{
        AuthenticatedPublisher, NamespacePermission,
        authorization::{require_namespace_permission, require_namespace_permission_locked},
    },
    error::{AppError, HttpResult},
    jobs::enqueue_deployment_verification,
    publication::{
        audit_metadata, normalized_identifier, normalized_version, optional_text, record_audit,
        required_text, sha256_bytes,
    },
    state::AppState,
};

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateNamespaceRequest {
    pub name: String,
    pub title: String,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreatePackageRequest {
    pub name: String,
    pub title: String,
    pub summary: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct GrantPublisherRequest {
    pub publisher_id: Uuid,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NamespaceResponse {
    pub id: Uuid,
    pub name: String,
    pub title: String,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PackageResponse {
    pub id: Uuid,
    pub namespace: String,
    pub name: String,
    pub title: String,
    pub summary: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct MembershipResponse {
    pub namespace: String,
    pub publisher_id: Uuid,
    pub role: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PublishReleaseRequest {
    pub version: String,
    pub summary: Option<String>,
    pub release_notes: Option<String>,
    #[serde(default = "empty_metadata")]
    pub metadata: serde_json::Value,
    pub deployments: Option<Vec<DeploymentInput>>,
    #[serde(default)]
    pub artifacts: Vec<ReleaseArtifactInput>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DeploymentInput {
    pub network: String,
    pub transaction_hash: String,
    pub output_index: u32,
    pub hash_type: String,
    pub code_hash: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReleaseArtifactInput {
    pub sha256: String,
    pub role: String,
    pub filename: String,
}

#[derive(Debug, Clone)]
struct NormalizedReleaseArtifact {
    digest: [u8; 32],
    role: String,
    filename: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ArtifactResponse {
    pub sha256: String,
    pub byte_length: u64,
    pub media_type: String,
    pub kind: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ReleaseResponse {
    pub id: Uuid,
    pub version: String,
    pub package: String,
    pub artifact_count: usize,
    pub deployment_count: usize,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterDeploymentRequest {
    pub executable_sha256: String,
    pub network: String,
    pub transaction_hash: String,
    pub output_index: u32,
    pub hash_type: String,
    pub code_hash: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeploymentResponse {
    pub id: Uuid,
    pub release_id: Uuid,
    pub executable_sha256: String,
    pub network: String,
    pub transaction_hash: String,
    pub output_index: u32,
    pub hash_type: String,
    pub code_hash: String,
    pub registered_by_publisher_id: Uuid,
    pub registration_kind: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LegacyInterfaceAttestationRequest {
    /// SHA-256 digest of the IDL artifact attached to this release.
    pub idl_sha256: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LegacyInterfaceAttestationResponse {
    pub id: Uuid,
    pub release_id: Uuid,
    pub interface_artifact_sha256: String,
    pub attested_by_publisher_id: Uuid,
}

type ExistingDeploymentRow = (Uuid, Uuid, Vec<u8>, i64, String, Vec<u8>, Uuid, String);

#[utoipa::path(
    post,
    path = "/namespaces",
    request_body = CreateNamespaceRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = NamespaceResponse), (status = 401), (status = 409), (status = 422))
)]
pub async fn create_namespace(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Json(request): Json<CreateNamespaceRequest>,
) -> HttpResult<(StatusCode, Json<NamespaceResponse>)> {
    let name = normalized_identifier("name", &request.name)?;
    let title = required_text("title", request.title, 128)?;
    let description = optional_text("description", request.description, 4096)?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    let row = sqlx::query_as::<_, NamespaceRow>(
        "INSERT INTO namespaces (normalized_name, title, description) VALUES ($1, $2, $3) \
         RETURNING id, normalized_name, title, description",
    )
    .bind(&name)
    .bind(&title)
    .bind(&description)
    .fetch_one(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    sqlx::query("INSERT INTO namespace_memberships (namespace_id, publisher_id, role) VALUES ($1, $2, 'owner')")
        .bind(row.id).bind(publisher.publisher_id).execute(&mut *transaction).await.map_err(AppError::from)?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "namespace_created",
        "namespace",
        row.id.to_string(),
        audit_metadata(&row.normalized_name),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((StatusCode::CREATED, Json(NamespaceResponse::from(row))))
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/members",
    params(("namespace" = String, Path)),
    request_body = GrantPublisherRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = MembershipResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn grant_publisher(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path(namespace): Path<String>,
    Json(request): Json<GrantPublisherRequest>,
) -> HttpResult<(StatusCode, Json<MembershipResponse>)> {
    let namespace = load_namespace(&state, &namespace).await?;
    require_namespace_permission(
        &state.db,
        publisher.publisher_id,
        namespace.id,
        NamespacePermission::ManageMembers,
    )
    .await?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    sqlx::query("INSERT INTO namespace_memberships (namespace_id, publisher_id, role) VALUES ($1, $2, 'publisher')")
        .bind(namespace.id).bind(request.publisher_id).execute(&mut *transaction).await.map_err(AppError::from)?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "namespace_member_granted",
        "namespace",
        namespace.id.to_string(),
        audit_metadata(&namespace.normalized_name),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(MembershipResponse {
            namespace: namespace.normalized_name,
            publisher_id: request.publisher_id,
            role: "publisher".to_string(),
        }),
    ))
}

#[utoipa::path(
    delete,
    path = "/namespaces/{namespace}/members/{publisher_id}",
    params(("namespace" = String, Path), ("publisher_id" = Uuid, Path)),
    security(("cookieAuth" = [])),
    responses((status = 204), (status = 401), (status = 403), (status = 404))
)]
pub async fn revoke_publisher(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path((namespace_name, publisher_id)): Path<(String, Uuid)>,
) -> HttpResult<StatusCode> {
    let namespace = load_namespace(&state, &namespace_name).await?;
    require_namespace_permission(
        &state.db,
        publisher.publisher_id,
        namespace.id,
        NamespacePermission::ManageMembers,
    )
    .await?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    let removed: Option<Uuid> = sqlx::query_scalar("DELETE FROM namespace_memberships WHERE namespace_id = $1 AND publisher_id = $2 AND role = 'publisher' RETURNING publisher_id")
        .bind(namespace.id).bind(publisher_id).fetch_optional(&mut *transaction).await.map_err(AppError::from)?;
    if removed.is_none() {
        return Err(AppError::NotFound(
            "publisher membership was not found".to_string(),
        ));
    }
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "namespace_member_revoked",
        "namespace",
        namespace.id.to_string(),
        audit_metadata(&namespace.normalized_name),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/packages",
    params(("namespace" = String, Path)),
    request_body = CreatePackageRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = PackageResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn create_package(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path(namespace_name): Path<String>,
    Json(request): Json<CreatePackageRequest>,
) -> HttpResult<(StatusCode, Json<PackageResponse>)> {
    let namespace = load_namespace(&state, &namespace_name).await?;
    let name = normalized_identifier("name", &request.name)?;
    let title = required_text("title", request.title, 128)?;
    let summary = optional_text("summary", request.summary, 280)?;
    let description = optional_text("description", request.description, 4096)?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    require_namespace_permission_locked(
        &mut transaction,
        publisher.publisher_id,
        namespace.id,
        NamespacePermission::Publish,
    )
    .await?;
    let row = sqlx::query_as::<_, PackageRow>(
        "INSERT INTO packages (namespace_id, normalized_name, title, summary, description) VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, normalized_name, title, summary, description",
    )
    .bind(namespace.id).bind(&name).bind(&title).bind(&summary).bind(&description).fetch_one(&mut *transaction).await.map_err(AppError::from)?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "package_created",
        "package",
        row.id.to_string(),
        audit_metadata(&format!(
            "{}/{}",
            namespace.normalized_name, row.normalized_name
        )),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(PackageResponse {
            id: row.id,
            namespace: namespace.normalized_name,
            name: row.normalized_name,
            title: row.title,
            summary: row.summary,
            description: row.description,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/artifacts",
    params(("namespace" = String, Path), ("x-artifact-kind" = String, Header), ("x-artifact-sha256" = Option<String>, Header)),
    request_body(content = String, content_type = "application/octet-stream"),
    security(("cookieAuth" = [])),
    responses((status = 201, body = ArtifactResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn upload_artifact(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path(namespace_name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<(StatusCode, Json<ArtifactResponse>)> {
    let namespace = load_namespace(&state, &namespace_name).await?;
    let kind = parse_artifact_kind(header(&headers, "x-artifact-kind")?)?;
    let media_type = header(&headers, "content-type")?.to_string();
    let expected_sha256 = headers
        .get("x-artifact-sha256")
        .map(|value| {
            value
                .to_str()
                .map_err(|_| AppError::BadRequest("x-artifact-sha256 must be text".to_string()))
        })
        .transpose()?
        .map(|value| sha256_bytes("x-artifact-sha256", value))
        .transpose()?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    require_namespace_permission_locked(
        &mut transaction,
        publisher.publisher_id,
        namespace.id,
        NamespacePermission::Publish,
    )
    .await?;
    let record = ArtifactService::new(
        state.storage.clone(),
        state.db.clone(),
        ArtifactLimits::default(),
    )
    .persist_in_transaction(
        ArtifactInput {
            kind,
            media_type,
            expected_sha256,
            bytes: body.to_vec(),
        },
        &mut transaction,
    )
    .await
    .map_err(artifact_error)?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "artifact_uploaded",
        "artifact",
        hex_digest(&record.sha256),
        audit_metadata(&namespace.normalized_name),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((StatusCode::CREATED, Json(ArtifactResponse::from(record))))
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/packages/{package}/releases",
    params(("namespace" = String, Path), ("package" = String, Path)),
    request_body = PublishReleaseRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = ReleaseResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn publish_release(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path((namespace_name, package_name)): Path<(String, String)>,
    Json(request): Json<PublishReleaseRequest>,
) -> HttpResult<(StatusCode, Json<ReleaseResponse>)> {
    let namespace = load_namespace(&state, &namespace_name).await?;
    let package_name = normalized_identifier("package", &package_name)?;
    let package_id: Uuid = sqlx::query_scalar("SELECT id FROM packages WHERE namespace_id = $1 AND normalized_name = $2 AND archived_at IS NULL")
        .bind(namespace.id).bind(&package_name).fetch_optional(&state.db).await.map_err(AppError::from)?
        .ok_or_else(|| AppError::NotFound("package was not found".to_string()))?;
    let version = normalized_version(&request.version)?;
    let summary = optional_text("summary", request.summary, 280)?;
    let release_notes = optional_text("release_notes", request.release_notes, 65_536)?;
    if !request.metadata.is_object() {
        return Err(AppError::UnprocessableEntity(
            "metadata must be a JSON object".to_string(),
        ));
    }
    let deployments = request.deployments.unwrap_or_default();
    let mut attachments = Vec::with_capacity(request.artifacts.len());
    for attachment in &request.artifacts {
        let digest = sha256_bytes("artifact sha256", &attachment.sha256)?;
        let role = parse_artifact_role(&attachment.role)?.to_string();
        validate_filename(&attachment.filename)?;
        attachments.push(NormalizedReleaseArtifact {
            digest,
            role,
            filename: attachment.filename.clone(),
        });
    }
    let executable_count = attachments
        .iter()
        .filter(|attachment| attachment.role == "executable")
        .count();
    if executable_count != 1 {
        return Err(AppError::UnprocessableEntity(
            "exactly one executable artifact is required".to_string(),
        ));
    }
    validate_binding_manifest_consistency(&state, &attachments).await?;
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    require_namespace_permission_locked(
        &mut transaction,
        publisher.publisher_id,
        namespace.id,
        NamespacePermission::Publish,
    )
    .await?;
    for attachment in &attachments {
        let metadata: Option<(String, String)> = sqlx::query_as(
            "SELECT kind::text, canonicalization::text FROM artifacts WHERE sha256 = $1",
        )
        .bind(attachment.digest.to_vec())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(AppError::from)?;
        let Some((kind, canonicalization)) = metadata else {
            return Err(AppError::UnprocessableEntity(
                "release references an artifact that is not stored".to_string(),
            ));
        };
        if kind != attachment.role {
            return Err(AppError::UnprocessableEntity(
                "release artifact role does not match stored artifact kind".to_string(),
            ));
        }
        if matches!(attachment.role.as_str(), "idl" | "binding_manifest")
            && canonicalization != "rfc8785"
        {
            return Err(AppError::UnprocessableEntity(
                "IDL and binding manifest attachments require RFC 8785 canonicalization"
                    .to_string(),
            ));
        }
    }
    let release_id: Uuid = sqlx::query_scalar("INSERT INTO releases (package_id, published_by_publisher_id, normalized_version, summary, release_notes, metadata) VALUES ($1, $2, $3, $4, $5, $6) RETURNING id")
        .bind(package_id).bind(publisher.publisher_id).bind(&version).bind(&summary).bind(&release_notes).bind(&request.metadata).fetch_one(&mut *transaction).await.map_err(AppError::from)?;
    for attachment in &attachments {
        sqlx::query("INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, $3::artifact_role, $4)")
            .bind(release_id)
            .bind(attachment.digest.to_vec())
            .bind(&attachment.role)
            .bind(&attachment.filename)
            .execute(&mut *transaction)
            .await
            .map_err(AppError::from)?;
    }
    for deployment in &deployments {
        let network = normalized_identifier("network", &deployment.network)?;
        let network_id: Uuid = sqlx::query_scalar("SELECT id FROM networks WHERE slug = $1")
            .bind(network)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| {
                AppError::UnprocessableEntity("deployment network is not registered".to_string())
            })?;
        let transaction_hash = sha256_bytes("transaction_hash", &deployment.transaction_hash)?;
        let code_hash = sha256_bytes("code_hash", &deployment.code_hash)?;
        let hash_type = parse_hash_type(&deployment.hash_type)?;
        let deployment_id: Uuid = sqlx::query_scalar("INSERT INTO deployment_references (release_id, network_id, transaction_hash, output_index, declared_hash_type, declared_code_hash) VALUES ($1, $2, $3, $4, $5::ckb_hash_type, $6) RETURNING id")
            .bind(release_id).bind(network_id).bind(transaction_hash.to_vec()).bind(i64::from(deployment.output_index)).bind(hash_type).bind(code_hash.to_vec()).fetch_one(&mut *transaction).await.map_err(AppError::from)?;
        enqueue_deployment_verification(&mut transaction, deployment_id).await?;
    }
    if state.vellum_claims_enabled {
        crate::vellum::issuance::enqueue(&mut transaction, release_id).await?;
    }
    let coordinate = format!("{}/{}@{}", namespace.normalized_name, package_name, version);
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "release_published",
        "release",
        release_id.to_string(),
        audit_metadata(&coordinate),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(ReleaseResponse {
            id: release_id,
            version,
            package: format!("{}/{}", namespace.normalized_name, package_name),
            artifact_count: request.artifacts.len(),
            deployment_count: deployments.len(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/packages/{package}/releases/{version}/deployments",
    params(("namespace" = String, Path), ("package" = String, Path), ("version" = String, Path)),
    request_body = RegisterDeploymentRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = DeploymentResponse), (status = 200, body = DeploymentResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn register_deployment(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path((namespace_name, package_name, version)): Path<(String, String, String)>,
    Json(request): Json<RegisterDeploymentRequest>,
) -> HttpResult<(StatusCode, Json<DeploymentResponse>)> {
    let namespace_name = normalized_identifier("namespace", &namespace_name)?;
    let package_name = normalized_identifier("package", &package_name)?;
    let version = normalized_version(&version)?;
    let network = normalized_identifier("network", &request.network)?;
    let executable_sha256 = sha256_bytes("executable_sha256", &request.executable_sha256)?;
    let transaction_hash = sha256_bytes("transaction_hash", &request.transaction_hash)?;
    let code_hash = sha256_bytes("code_hash", &request.code_hash)?;
    let hash_type = parse_hash_type(&request.hash_type)?;

    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    let release: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT releases.id, namespaces.id FROM releases \
         INNER JOIN packages ON packages.id = releases.package_id \
         INNER JOIN namespaces ON namespaces.id = packages.namespace_id \
         WHERE namespaces.normalized_name = $1 \
           AND packages.normalized_name = $2 \
           AND releases.normalized_version = $3 \
           AND packages.archived_at IS NULL \
         FOR UPDATE OF releases",
    )
    .bind(&namespace_name)
    .bind(&package_name)
    .bind(&version)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let Some((release_id, namespace_id)) = release else {
        return Err(AppError::NotFound("release was not found".to_string()));
    };
    let membership_role: Option<String> = sqlx::query_scalar(
        "SELECT namespace_memberships.role::text FROM namespace_memberships \
         INNER JOIN publishers ON publishers.id = namespace_memberships.publisher_id \
         WHERE namespace_memberships.namespace_id = $1 \
           AND namespace_memberships.publisher_id = $2 \
           AND publishers.status = 'active'::publisher_status",
    )
    .bind(namespace_id)
    .bind(publisher.publisher_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let registration_kind = if membership_role
        .as_deref()
        .is_some_and(|role| matches!(role, "owner" | "publisher"))
    {
        "publisher"
    } else {
        "community"
    };

    let network_id: Uuid = sqlx::query_scalar("SELECT id FROM networks WHERE slug = $1")
        .bind(&network)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| {
            AppError::UnprocessableEntity("deployment network is not registered".to_string())
        })?;
    let executable_artifact_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM release_artifacts \
         WHERE release_id = $1 AND artifact_sha256 = $2 AND role = 'executable'",
    )
    .bind(release_id)
    .bind(executable_sha256.to_vec())
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| {
        AppError::UnprocessableEntity(
            "executable_sha256 must identify this release's executable artifact".to_string(),
        )
    })?;

    let existing: Option<ExistingDeploymentRow> =
        sqlx::query_as(
        "SELECT id, executable_artifact_id, transaction_hash, output_index, declared_hash_type::text, declared_code_hash, registered_by_publisher_id, registration_kind::text FROM deployment_references \
         WHERE release_id = $1 AND network_id = $2 AND transaction_hash = $3 AND output_index = $4",
    )
    .bind(release_id)
    .bind(network_id)
    .bind(transaction_hash.to_vec())
    .bind(i64::from(request.output_index))
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    if let Some((
        id,
        stored_executable_id,
        stored_transaction_hash,
        stored_output_index,
        stored_hash_type,
        stored_code_hash,
        registered_by_publisher_id,
        stored_registration_kind,
    )) = existing
    {
        if stored_executable_id != executable_artifact_id
            || stored_transaction_hash != transaction_hash.to_vec()
            || stored_output_index != i64::from(request.output_index)
            || stored_hash_type != hash_type
            || stored_code_hash != code_hash.to_vec()
        {
            return Err(AppError::Conflict(
                "deployment registration conflicts with existing immutable state".to_string(),
            ));
        }
        transaction.commit().await.map_err(AppError::from)?;
        return Ok((
            StatusCode::OK,
            Json(DeploymentResponse {
                id,
                release_id,
                executable_sha256: format!("0x{}", hex::encode(executable_sha256)),
                network,
                transaction_hash: format!("0x{}", hex::encode(transaction_hash)),
                output_index: request.output_index,
                hash_type: hash_type.to_string(),
                code_hash: format!("0x{}", hex::encode(code_hash)),
                registered_by_publisher_id,
                registration_kind: stored_registration_kind,
            }),
        ));
    }

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO deployment_references \
         (release_id, network_id, executable_artifact_id, transaction_hash, output_index, declared_hash_type, declared_code_hash, registered_by_publisher_id, registration_kind) \
         VALUES ($1, $2, $3, $4, $5, $6::ckb_hash_type, $7, $8, $9::deployment_registration_kind) RETURNING id",
    )
    .bind(release_id)
    .bind(network_id)
    .bind(executable_artifact_id)
    .bind(transaction_hash.to_vec())
    .bind(i64::from(request.output_index))
    .bind(hash_type)
    .bind(code_hash.to_vec())
    .bind(publisher.publisher_id)
    .bind(registration_kind)
    .fetch_one(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    enqueue_deployment_verification(&mut transaction, id).await?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "deployment_registered",
        "deployment_reference",
        id.to_string(),
        serde_json::json!({
            "release_id": release_id,
            "network": network,
            "transaction_hash": format!("0x{}", hex::encode(transaction_hash)),
            "output_index": request.output_index,
            "registration_kind": registration_kind,
        }),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(DeploymentResponse {
            id,
            release_id,
            executable_sha256: format!("0x{}", hex::encode(executable_sha256)),
            network,
            transaction_hash: format!("0x{}", hex::encode(transaction_hash)),
            output_index: request.output_index,
            hash_type: hash_type.to_string(),
            code_hash: format!("0x{}", hex::encode(code_hash)),
            registered_by_publisher_id: publisher.publisher_id,
            registration_kind: registration_kind.to_string(),
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/namespaces/{namespace}/packages/{package}/releases/{version}/interface-attestation",
    params(("namespace" = String, Path), ("package" = String, Path), ("version" = String, Path)),
    request_body = LegacyInterfaceAttestationRequest,
    security(("cookieAuth" = [])),
    responses((status = 201, body = LegacyInterfaceAttestationResponse), (status = 200, body = LegacyInterfaceAttestationResponse), (status = 401), (status = 403), (status = 404), (status = 409), (status = 422))
)]
pub async fn attest_legacy_interface(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path((namespace_name, package_name, version)): Path<(String, String, String)>,
    Json(request): Json<LegacyInterfaceAttestationRequest>,
) -> HttpResult<(StatusCode, Json<LegacyInterfaceAttestationResponse>)> {
    let namespace_name = normalized_identifier("namespace", &namespace_name)?;
    let package_name = normalized_identifier("package", &package_name)?;
    let version = normalized_version(&version)?;
    let requested_digest = sha256_bytes("idl_sha256", &request.idl_sha256)?;

    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    let release: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT releases.id, namespaces.id FROM releases \
         INNER JOIN packages ON packages.id = releases.package_id \
         INNER JOIN namespaces ON namespaces.id = packages.namespace_id \
         WHERE namespaces.normalized_name = $1 \
           AND packages.normalized_name = $2 \
           AND releases.normalized_version = $3 \
           AND packages.archived_at IS NULL \
         FOR UPDATE OF releases",
    )
    .bind(&namespace_name)
    .bind(&package_name)
    .bind(&version)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let Some((release_id, namespace_id)) = release else {
        return Err(AppError::NotFound("release was not found".to_string()));
    };
    require_namespace_permission_locked(
        &mut transaction,
        publisher.publisher_id,
        namespace_id,
        NamespacePermission::Publish,
    )
    .await?;
    let attachment: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
        "SELECT id, artifact_sha256 FROM release_artifacts \
         WHERE release_id = $1 AND role = 'idl'::artifact_role",
    )
    .bind(release_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let Some((interface_artifact_id, artifact_digest)) = attachment else {
        return Err(AppError::UnprocessableEntity(
            "legacy interface attestation requires an IDL artifact attached to the release"
                .to_string(),
        ));
    };
    if artifact_digest != requested_digest {
        return Err(AppError::UnprocessableEntity(
            "idl_sha256 does not match the release IDL attachment".to_string(),
        ));
    }
    let evidence = serde_json::json!({
        "schema_version": 1,
        "method": "publisher_attestation",
        "idl_sha256": hex_digest(&requested_digest),
        "attested_by_publisher_id": publisher.publisher_id,
    });
    let inserted_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO verification_claims \
         (release_id, interface_artifact_id, claim_type, status, issuer, issuer_publisher_id, evidence) \
         VALUES ($1, $2, 'legacy_interface_attestation'::verification_claim_type, 'verified', 'publisher', $3, $4) \
         ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(release_id)
    .bind(interface_artifact_id)
    .bind(publisher.publisher_id)
    .bind(&evidence)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let created = inserted_id.is_some();
    let id = if let Some(id) = inserted_id {
        record_audit(
            &mut transaction,
            publisher.publisher_id,
            "legacy_interface_attested",
            "release",
            release_id.to_string(),
            evidence.clone(),
        )
        .await?;
        id
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM verification_claims \
             WHERE release_id = $1 AND interface_artifact_id = $2 \
               AND issuer = 'publisher'::verification_claim_issuer \
               AND issuer_publisher_id = $3 \
               AND claim_type = 'legacy_interface_attestation'::verification_claim_type",
        )
        .bind(release_id)
        .bind(interface_artifact_id)
        .bind(publisher.publisher_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(AppError::from)?
    };
    transaction.commit().await.map_err(AppError::from)?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(LegacyInterfaceAttestationResponse {
            id,
            release_id,
            interface_artifact_sha256: hex_digest(&requested_digest),
            attested_by_publisher_id: publisher.publisher_id,
        }),
    ))
}

async fn validate_binding_manifest_consistency(
    state: &AppState,
    attachments: &[NormalizedReleaseArtifact],
) -> HttpResult<()> {
    let Some(manifest) = attachments
        .iter()
        .find(|attachment| attachment.role == "binding_manifest")
    else {
        return Ok(());
    };
    let idl = attachments
        .iter()
        .find(|attachment| attachment.role == "idl")
        .ok_or_else(|| {
            AppError::UnprocessableEntity(
                "a binding manifest requires an IDL attachment".to_string(),
            )
        })?;
    let executable = attachments
        .iter()
        .find(|attachment| attachment.role == "executable")
        .expect("executable count was validated before manifest checks");
    let service = ArtifactService::new(
        state.storage.clone(),
        state.db.clone(),
        ArtifactLimits::default(),
    );
    let manifest_bytes = service
        .retrieve(manifest.digest)
        .await
        .map_err(artifact_error)?
        .bytes;
    let manifest = BindingManifest::from_canonical_bytes(&manifest_bytes).map_err(|error| {
        AppError::UnprocessableEntity(format!("invalid binding manifest: {error}"))
    })?;
    let idl_digest = hex_prefixed(idl.digest);
    if manifest.idl_sha256 != idl_digest {
        return Err(AppError::UnprocessableEntity(
            "binding manifest IDL digest does not match the attached IDL".to_string(),
        ));
    }
    if manifest.idl_file != idl.filename || manifest.executable_file != executable.filename {
        return Err(AppError::UnprocessableEntity(
            "binding manifest filenames do not match the attached artifacts".to_string(),
        ));
    }
    let executable_bytes = service
        .retrieve(executable.digest)
        .await
        .map_err(artifact_error)?
        .bytes;
    let expected_bound_hash = hex_prefixed(ckb_data_hash(&executable_bytes));
    if manifest.bound_code_data_ckb_hash != expected_bound_hash {
        return Err(AppError::UnprocessableEntity(
            "binding manifest executable hash does not match the attached executable".to_string(),
        ));
    }
    let expected_length = u64::try_from(executable_bytes.len()).expect("usize fits u64");
    if manifest.bound_code_data_bytes != expected_length {
        return Err(AppError::UnprocessableEntity(
            "binding manifest executable length does not match the attached executable".to_string(),
        ));
    }
    Ok(())
}

async fn load_namespace(state: &AppState, name: &str) -> HttpResult<NamespaceRow> {
    normalized_identifier("namespace", name)?;
    sqlx::query_as(
        "SELECT id, normalized_name, title, description FROM namespaces WHERE normalized_name = $1",
    )
    .bind(name)
    .fetch_optional(&state.db)
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| AppError::NotFound("namespace was not found".to_string()))
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> HttpResult<&'a str> {
    headers
        .get(name)
        .ok_or_else(|| AppError::BadRequest(format!("{name} header is required")))?
        .to_str()
        .map_err(|_| AppError::BadRequest(format!("{name} header must be text")))
}

fn parse_artifact_kind(value: &str) -> HttpResult<ArtifactKind> {
    match value {
        "idl" => Ok(ArtifactKind::Idl),
        "binding_manifest" => Ok(ArtifactKind::BindingManifest),
        "executable" => Ok(ArtifactKind::Executable),
        "source_archive" => Ok(ArtifactKind::SourceArchive),
        "documentation" => Ok(ArtifactKind::Documentation),
        "other" => Ok(ArtifactKind::Other),
        _ => Err(AppError::UnprocessableEntity(
            "x-artifact-kind is invalid".to_string(),
        )),
    }
}

fn parse_artifact_role(value: &str) -> HttpResult<&str> {
    if matches!(
        value,
        "idl" | "binding_manifest" | "executable" | "source_archive" | "documentation" | "other"
    ) {
        Ok(value)
    } else {
        Err(AppError::UnprocessableEntity(
            "artifact role is invalid".to_string(),
        ))
    }
}

fn parse_hash_type(value: &str) -> HttpResult<&str> {
    if matches!(value, "data" | "data1" | "data2" | "type") {
        Ok(value)
    } else {
        Err(AppError::UnprocessableEntity(
            "hash_type is invalid".to_string(),
        ))
    }
}

fn validate_filename(value: &str) -> HttpResult<()> {
    if value.is_empty() || value.chars().count() > 255 || value.contains(['/', '\\']) {
        Err(AppError::UnprocessableEntity(
            "artifact filename is invalid".to_string(),
        ))
    } else {
        Ok(())
    }
}

fn artifact_error(error: ArtifactError) -> AppError {
    match error {
        ArtifactError::TooLarge { .. }
        | ArtifactError::InvalidMediaType { .. }
        | ArtifactError::DigestMismatch
        | ArtifactError::InvalidIdl(_)
        | ArtifactError::InvalidBindingManifest(_) => {
            AppError::UnprocessableEntity(error.to_string())
        }
        ArtifactError::MetadataConflict { .. } | ArtifactError::StoredBytesConflict { .. } => {
            AppError::Conflict(error.to_string())
        }
        ArtifactError::NotFound { .. } => AppError::NotFound(error.to_string()),
        ArtifactError::Storage(_)
        | ArtifactError::Database(_)
        | ArtifactError::StorageCorruption { .. } => {
            AppError::ServiceUnavailable(error.to_string())
        }
    }
}

fn hex_digest(value: &[u8; 32]) -> String {
    format!("0x{}", hex::encode(value))
}
fn empty_metadata() -> serde_json::Value {
    serde_json::json!({})
}

impl From<ArtifactRecord> for ArtifactResponse {
    fn from(record: ArtifactRecord) -> Self {
        let kind = match record.kind {
            ArtifactKind::Idl => "idl",
            ArtifactKind::BindingManifest => "binding_manifest",
            ArtifactKind::Executable => "executable",
            ArtifactKind::SourceArchive => "source_archive",
            ArtifactKind::Documentation => "documentation",
            ArtifactKind::Other => "other",
        };
        Self {
            sha256: hex_digest(&record.sha256),
            byte_length: record.byte_length,
            media_type: record.media_type,
            kind: kind.to_string(),
        }
    }
}

#[derive(sqlx::FromRow)]
struct NamespaceRow {
    id: Uuid,
    normalized_name: String,
    title: String,
    description: Option<String>,
}
impl From<NamespaceRow> for NamespaceResponse {
    fn from(row: NamespaceRow) -> Self {
        Self {
            id: row.id,
            name: row.normalized_name,
            title: row.title,
            description: row.description,
        }
    }
}
#[derive(sqlx::FromRow)]
struct PackageRow {
    id: Uuid,
    normalized_name: String,
    title: String,
    summary: Option<String>,
    description: Option<String>,
}
