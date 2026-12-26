use axum::{
    Json,
    extract::{Path, Query, State},
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::FromRow;
use std::collections::HashMap;
use uuid::Uuid;

use crate::{
    error::{AppError, HttpResult},
    read::{
        Cursor, DeploymentRegistrationState, DeploymentVerificationResponse, PageMetadata,
        PageQuery, PageRequest, VERIFICATION_FRESHNESS_SECS, VerificationFreshness,
        VerificationState, m1_pending_verification,
    },
    state::AppState,
};

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicNamespace {
    pub id: Uuid,
    pub name: String,
    pub title: String,
    pub description: Option<String>,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicPackage {
    pub id: Uuid,
    pub namespace: String,
    pub name: String,
    pub title: String,
    pub summary: Option<String>,
    pub description: Option<String>,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicRelease {
    pub id: Uuid,
    pub version: String,
    pub summary: Option<String>,
    pub idl_sha256: Option<String>,
    pub binding_manifest_sha256: Option<String>,
    pub legacy_interface_attestation: VerificationState,
    pub deployment_registration: DeploymentRegistrationState,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicArtifactAttachment {
    pub sha256: String,
    pub role: String,
    pub filename: String,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicDeployment {
    pub id: Uuid,
    pub network: String,
    pub transaction_hash: String,
    pub output_index: i64,
    pub hash_type: String,
    pub code_hash: String,
    pub verification: DeploymentVerificationResponse,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PublicReleaseDetail {
    pub id: Uuid,
    pub namespace: String,
    pub package: String,
    pub version: String,
    pub summary: Option<String>,
    pub release_notes: Option<String>,
    pub metadata: serde_json::Value,
    pub idl_sha256: Option<String>,
    pub binding_manifest_sha256: Option<String>,
    pub legacy_interface_attestation: VerificationState,
    pub deployment_registration: DeploymentRegistrationState,
    pub artifacts: Vec<PublicArtifactAttachment>,
    pub deployments: Vec<PublicDeployment>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NamespacePage {
    pub items: Vec<PublicNamespace>,
    pub page: PageMetadata,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PackagePage {
    pub items: Vec<PublicPackage>,
    pub page: PageMetadata,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ReleasePage {
    pub items: Vec<PublicRelease>,
    pub page: PageMetadata,
}

#[utoipa::path(get, path="/namespaces", params(PageQuery), responses((status=200, body=NamespacePage), (status=400)))]
pub async fn list_namespaces(
    State(state): State<AppState>,
    Query(query): Query<PageQuery>,
) -> HttpResult<Json<NamespacePage>> {
    let request = PageRequest::try_from(query)?;
    let cursor = request.cursor.as_ref();
    let rows = sqlx::query_as::<_, NamespaceRow>("SELECT id, normalized_name, title, description FROM namespaces WHERE ($1::text IS NULL OR (normalized_name, id) > ($1, $2)) ORDER BY normalized_name, id LIMIT $3")
        .bind(cursor.map(|c| c.sort_key.as_str())).bind(cursor.map(|c| c.id)).bind(i64::from(request.limit) + 1).fetch_all(&state.db).await.map_err(AppError::from)?;
    Ok(Json(namespace_page(rows, request.limit)))
}

#[utoipa::path(get, path="/namespaces/{namespace}", params(("namespace"=String, Path)), responses((status=200, body=PublicNamespace), (status=404)))]
pub async fn get_namespace(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> HttpResult<Json<PublicNamespace>> {
    let row = sqlx::query_as::<_, NamespaceRow>(
        "SELECT id, normalized_name, title, description FROM namespaces WHERE normalized_name=$1",
    )
    .bind(name)
    .fetch_optional(&state.db)
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| AppError::NotFound("namespace was not found".to_string()))?;
    Ok(Json(row.into()))
}

#[utoipa::path(get, path="/namespaces/{namespace}/packages", params(("namespace"=String, Path), PageQuery), responses((status=200, body=PackagePage), (status=400), (status=404)))]
pub async fn list_packages(
    State(state): State<AppState>,
    Path(namespace): Path<String>,
    Query(query): Query<PageQuery>,
) -> HttpResult<Json<PackagePage>> {
    let request = PageRequest::try_from(query)?;
    let ns = namespace_id(&state, &namespace).await?;
    let cursor = request.cursor.as_ref();
    let rows=sqlx::query_as::<_,PackageRow>("SELECT packages.id, namespaces.normalized_name AS namespace, packages.normalized_name, packages.title, packages.summary, packages.description FROM packages INNER JOIN namespaces ON namespaces.id=packages.namespace_id WHERE packages.namespace_id=$1 AND ($2::text IS NULL OR (packages.normalized_name, packages.id)>($2,$3)) ORDER BY packages.normalized_name, packages.id LIMIT $4")
        .bind(ns).bind(cursor.map(|c|c.sort_key.as_str())).bind(cursor.map(|c|c.id)).bind(i64::from(request.limit)+1).fetch_all(&state.db).await.map_err(AppError::from)?;
    Ok(Json(package_page(rows, request.limit)))
}

#[utoipa::path(get, path="/namespaces/{namespace}/packages/{package}", params(("namespace"=String, Path),("package"=String, Path)), responses((status=200, body=PublicPackage),(status=404)))]
pub async fn get_package(
    State(state): State<AppState>,
    Path((namespace, package)): Path<(String, String)>,
) -> HttpResult<Json<PublicPackage>> {
    Ok(Json(
        package_row(&state, &namespace, &package).await?.into(),
    ))
}

#[utoipa::path(get, path="/namespaces/{namespace}/packages/{package}/releases", params(("namespace"=String, Path),("package"=String, Path),PageQuery), responses((status=200, body=ReleasePage),(status=400),(status=404)))]
pub async fn list_releases(
    State(state): State<AppState>,
    Path((namespace, package)): Path<(String, String)>,
    Query(query): Query<PageQuery>,
) -> HttpResult<Json<ReleasePage>> {
    let request = PageRequest::try_from(query)?;
    let pkg = package_row(&state, &namespace, &package).await?;
    let cursor = request.cursor.as_ref();
    let rows=sqlx::query_as::<_,ReleaseRow>("SELECT id, normalized_version, summary FROM releases WHERE package_id=$1 AND ($2::text IS NULL OR (normalized_version,id)>($2,$3)) ORDER BY normalized_version,id LIMIT $4").bind(pkg.id).bind(cursor.map(|c|c.sort_key.as_str())).bind(cursor.map(|c|c.id)).bind(i64::from(request.limit)+1).fetch_all(&state.db).await.map_err(AppError::from)?;
    Ok(Json(release_page(&state, rows, request.limit).await?))
}

#[utoipa::path(get, path="/namespaces/{namespace}/packages/{package}/releases/{version}", params(("namespace"=String, Path),("package"=String, Path),("version"=String, Path)), responses((status=200, body=PublicReleaseDetail),(status=404)))]
pub async fn get_release_by_version(
    State(state): State<AppState>,
    Path((namespace, package, version)): Path<(String, String, String)>,
) -> HttpResult<Json<PublicReleaseDetail>> {
    let pkg = package_row(&state, &namespace, &package).await?;
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM releases WHERE package_id=$1 AND normalized_version=$2")
            .bind(pkg.id)
            .bind(version)
            .fetch_optional(&state.db)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::NotFound("release was not found".to_string()))?;
    Ok(Json(release_detail(&state, id).await?))
}

#[utoipa::path(get, path="/releases/{release_id}", params(("release_id"=Uuid, Path)), responses((status=200, body=PublicReleaseDetail),(status=404)))]
pub async fn get_release(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> HttpResult<Json<PublicReleaseDetail>> {
    Ok(Json(release_detail(&state, id).await?))
}

async fn namespace_id(state: &AppState, name: &str) -> HttpResult<Uuid> {
    sqlx::query_scalar("SELECT id FROM namespaces WHERE normalized_name=$1")
        .bind(name)
        .fetch_optional(&state.db)
        .await
        .map_err(AppError::from)?
        .ok_or_else(|| AppError::NotFound("namespace was not found".to_string()))
}
async fn package_row(state: &AppState, ns: &str, name: &str) -> HttpResult<PackageRow> {
    sqlx::query_as("SELECT packages.id, namespaces.normalized_name AS namespace, packages.normalized_name, packages.title, packages.summary, packages.description FROM packages INNER JOIN namespaces ON namespaces.id=packages.namespace_id WHERE namespaces.normalized_name=$1 AND packages.normalized_name=$2").bind(ns).bind(name).fetch_optional(&state.db).await.map_err(AppError::from)?.ok_or_else(||AppError::NotFound("package was not found".to_string()))
}
async fn release_detail(state: &AppState, id: Uuid) -> HttpResult<PublicReleaseDetail> {
    let row=sqlx::query_as::<_,ReleaseDetailRow>("SELECT releases.id, namespaces.normalized_name AS namespace, packages.normalized_name AS package, releases.normalized_version, releases.summary, releases.release_notes, releases.metadata FROM releases INNER JOIN packages ON packages.id=releases.package_id INNER JOIN namespaces ON namespaces.id=packages.namespace_id WHERE releases.id=$1").bind(id).fetch_optional(&state.db).await.map_err(AppError::from)?.ok_or_else(||AppError::NotFound("release was not found".to_string()))?;
    let artifacts=sqlx::query_as::<_,AttachmentRow>("SELECT artifact_sha256, role::text AS role, filename FROM release_artifacts WHERE release_id=$1 ORDER BY created_at,id").bind(id).fetch_all(&state.db).await.map_err(AppError::from)?;
    let has_idl = artifacts.iter().any(|a| a.role == "idl");
    let idl = artifacts
        .iter()
        .find(|a| a.role == "idl")
        .map(|a| hex_digest(&a.artifact_sha256));
    let manifest = artifacts
        .iter()
        .find(|a| a.role == "binding_manifest")
        .map(|a| hex_digest(&a.artifact_sha256));
    let legacy_interface_attestation = legacy_interface_attestation(state, id).await?;
    let deployments=sqlx::query_as::<_,DeploymentRow>("SELECT deployment_references.id, networks.slug AS network, transaction_hash, output_index, declared_hash_type::text AS hash_type, declared_code_hash AS code_hash FROM deployment_references INNER JOIN networks ON networks.id=deployment_references.network_id WHERE release_id=$1 ORDER BY deployment_references.created_at,id").bind(id).fetch_all(&state.db).await.map_err(AppError::from)?;
    let deployment_registration = if deployments.is_empty() {
        DeploymentRegistrationState::None
    } else {
        DeploymentRegistrationState::Registered
    };
    let mut public_deployments = Vec::with_capacity(deployments.len());
    for d in deployments {
        public_deployments.push(PublicDeployment {
            id: d.id,
            network: d.network,
            transaction_hash: hex_digest(&d.transaction_hash),
            output_index: d.output_index,
            hash_type: d.hash_type,
            code_hash: hex_digest(&d.code_hash),
            verification: deployment_verification(state, d.id, has_idl).await?,
        });
    }
    Ok(PublicReleaseDetail {
        id: row.id,
        namespace: row.namespace,
        package: row.package,
        version: row.normalized_version,
        summary: row.summary,
        release_notes: row.release_notes,
        metadata: row.metadata,
        idl_sha256: idl,
        binding_manifest_sha256: manifest,
        legacy_interface_attestation,
        deployment_registration,
        artifacts: artifacts
            .into_iter()
            .map(|a| PublicArtifactAttachment {
                sha256: hex_digest(&a.artifact_sha256),
                role: a.role,
                filename: a.filename,
            })
            .collect(),
        deployments: public_deployments,
    })
}

async fn legacy_interface_attestation(
    state: &AppState,
    release_id: Uuid,
) -> HttpResult<VerificationState> {
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status::text FROM verification_claims \
         WHERE release_id = $1 \
           AND claim_type = 'legacy_interface_attestation'::verification_claim_type \
           AND issuer = 'publisher'::verification_claim_issuer \
         ORDER BY recorded_at DESC, id DESC LIMIT 1",
    )
    .bind(release_id)
    .fetch_optional(&state.db)
    .await
    .map_err(AppError::from)?;
    Ok(match status.as_deref() {
        Some("verified") => VerificationState::PublisherAttested,
        Some("failed") => VerificationState::Failed,
        Some("unavailable") => VerificationState::Unavailable,
        _ => VerificationState::NotApplicable,
    })
}
fn namespace_page(mut rows: Vec<NamespaceRow>, limit: u16) -> NamespacePage {
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let r = rows.last().expect("nonempty page has a last row");
        Cursor {
            sort_key: r.normalized_name.clone(),
            id: r.id,
        }
        .encode()
    });
    NamespacePage {
        items: rows.into_iter().map(Into::into).collect(),
        page: PageMetadata {
            limit,
            next_cursor: next,
        },
    }
}
fn package_page(mut rows: Vec<PackageRow>, limit: u16) -> PackagePage {
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let r = rows.last().expect("nonempty page has a last row");
        Cursor {
            sort_key: r.normalized_name.clone(),
            id: r.id,
        }
        .encode()
    });
    PackagePage {
        items: rows.into_iter().map(Into::into).collect(),
        page: PageMetadata {
            limit,
            next_cursor: next,
        },
    }
}
async fn release_page(
    state: &AppState,
    mut rows: Vec<ReleaseRow>,
    limit: u16,
) -> HttpResult<ReleasePage> {
    let has_more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = has_more.then(|| {
        let r = rows.last().expect("nonempty page has a last row");
        Cursor {
            sort_key: r.normalized_version.clone(),
            id: r.id,
        }
        .encode()
    });
    let mut items = Vec::new();
    for r in rows {
        let d = release_detail(state, r.id).await?;
        items.push(PublicRelease {
            id: r.id,
            version: r.normalized_version,
            summary: r.summary,
            idl_sha256: d.idl_sha256,
            binding_manifest_sha256: d.binding_manifest_sha256,
            legacy_interface_attestation: d.legacy_interface_attestation,
            deployment_registration: d.deployment_registration,
        });
    }
    Ok(ReleasePage {
        items,
        page: PageMetadata {
            limit,
            next_cursor: next,
        },
    })
}
fn hex_digest(v: &[u8]) -> String {
    format!("0x{}", hex::encode(v))
}
#[derive(FromRow)]
struct NamespaceRow {
    id: Uuid,
    normalized_name: String,
    title: String,
    description: Option<String>,
}
impl From<NamespaceRow> for PublicNamespace {
    fn from(r: NamespaceRow) -> Self {
        Self {
            id: r.id,
            name: r.normalized_name,
            title: r.title,
            description: r.description,
        }
    }
}
#[derive(FromRow)]
struct PackageRow {
    id: Uuid,
    namespace: String,
    normalized_name: String,
    title: String,
    summary: Option<String>,
    description: Option<String>,
}
impl From<PackageRow> for PublicPackage {
    fn from(r: PackageRow) -> Self {
        Self {
            id: r.id,
            namespace: r.namespace,
            name: r.normalized_name,
            title: r.title,
            summary: r.summary,
            description: r.description,
        }
    }
}
#[derive(FromRow)]
struct ReleaseRow {
    id: Uuid,
    normalized_version: String,
    summary: Option<String>,
}
#[derive(FromRow)]
struct ReleaseDetailRow {
    id: Uuid,
    namespace: String,
    package: String,
    normalized_version: String,
    summary: Option<String>,
    release_notes: Option<String>,
    metadata: serde_json::Value,
}
#[derive(FromRow)]
struct AttachmentRow {
    artifact_sha256: Vec<u8>,
    role: String,
    filename: String,
}
#[derive(FromRow)]
struct DeploymentRow {
    id: Uuid,
    network: String,
    transaction_hash: Vec<u8>,
    output_index: i64,
    hash_type: String,
    code_hash: Vec<u8>,
}

#[derive(Debug, FromRow)]
struct VerificationClaimRow {
    claim_type: String,
    status: String,
    evidence: serde_json::Value,
    observed_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
}

async fn deployment_verification(
    state: &AppState,
    deployment_id: Uuid,
    has_idl: bool,
) -> HttpResult<DeploymentVerificationResponse> {
    let claims = sqlx::query_as::<_, VerificationClaimRow>(
        "SELECT DISTINCT ON (claim_type) claim_type::text AS claim_type, status::text AS status, evidence, observed_at, expires_at \
         FROM verification_claims \
         WHERE deployment_reference_id = $1 AND issuer = 'registry'::verification_claim_issuer \
         ORDER BY claim_type, recorded_at DESC, id DESC",
    )
    .bind(deployment_id)
    .fetch_all(&state.db)
    .await
    .map_err(AppError::from)?;
    if claims.is_empty() {
        return Ok(m1_pending_verification(has_idl));
    }

    let mut latest = HashMap::new();
    for claim in claims {
        latest.entry(claim.claim_type.clone()).or_insert(claim);
    }
    let newest = latest.values().max_by_key(|claim| claim.observed_at);
    let now = Utc::now();
    let (observed_at_unix_secs, checked_at_unix_secs) = newest
        .map(|claim| {
            let observed = timestamp_secs(claim.observed_at);
            (Some(observed), Some(claim_checked_at_unix_secs(claim)))
        })
        .unwrap_or((None, None));
    let freshness = if latest.values().any(|claim| claim_is_stale(claim, now)) {
        VerificationFreshness::Stale
    } else {
        VerificationFreshness::Fresh
    };
    let state_for = |claim_type: &str, default: VerificationState| {
        let Some(claim) = latest.get(claim_type) else {
            return default;
        };
        let state = claim_state(&claim.status);
        if claim_is_stale(claim, now) && matches!(state, VerificationState::Verified) {
            VerificationState::Unavailable
        } else {
            state
        }
    };
    let deployment_inclusion = state_for("deployment_inclusion", VerificationState::Pending);
    let deployment_identity = state_for("deployment_identity", VerificationState::Pending);
    let deployment_liveness = state_for("deployment_liveness", VerificationState::Pending);
    let idl_binding = if has_idl {
        state_for("idl_binding", VerificationState::Pending)
    } else {
        VerificationState::NotApplicable
    };
    let status = aggregate_status([
        &deployment_inclusion,
        &deployment_identity,
        &deployment_liveness,
        &idl_binding,
    ]);
    Ok(DeploymentVerificationResponse {
        status,
        deployment_inclusion,
        deployment_identity,
        deployment_liveness,
        idl_binding,
        observed_at_unix_secs,
        checked_at_unix_secs,
        freshness,
    })
}

fn timestamp_secs(value: DateTime<Utc>) -> u64 {
    u64::try_from(value.timestamp()).unwrap_or(0)
}

fn claim_checked_at_unix_secs(claim: &VerificationClaimRow) -> u64 {
    claim
        .evidence
        .get("checked_at_unix_secs")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(|| timestamp_secs(claim.observed_at))
}

fn verification_age_secs(now_unix_secs: i64, checked_at_unix_secs: u64) -> u64 {
    now_unix_secs
        .saturating_sub(i64::try_from(checked_at_unix_secs).unwrap_or(i64::MAX))
        .max(0) as u64
}

fn claim_is_stale(claim: &VerificationClaimRow, now: DateTime<Utc>) -> bool {
    verification_age_secs(now.timestamp(), claim_checked_at_unix_secs(claim))
        > VERIFICATION_FRESHNESS_SECS
        || claim.expires_at.is_some_and(|expires| expires < now)
}

fn claim_state(status: &str) -> VerificationState {
    match status {
        "verified" => VerificationState::Verified,
        "failed" => VerificationState::Failed,
        "unavailable" => VerificationState::Unavailable,
        _ => VerificationState::Unavailable,
    }
}

fn aggregate_status(states: [&VerificationState; 4]) -> VerificationState {
    if states
        .iter()
        .any(|state| matches!(state, VerificationState::Failed))
    {
        VerificationState::Failed
    } else if states
        .iter()
        .any(|state| matches!(state, VerificationState::Unavailable))
    {
        VerificationState::Unavailable
    } else if states
        .iter()
        .any(|state| matches!(state, VerificationState::Pending))
    {
        VerificationState::Pending
    } else {
        VerificationState::Verified
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_statuses_are_mapped_without_inventing_values() {
        assert!(matches!(
            claim_state("verified"),
            VerificationState::Verified
        ));
        assert!(matches!(claim_state("failed"), VerificationState::Failed));
        assert!(matches!(
            claim_state("unexpected"),
            VerificationState::Unavailable
        ));
        assert_eq!(
            serde_json::to_value(VerificationState::PublisherAttested).unwrap(),
            serde_json::json!("publisher_attested")
        );
    }

    #[test]
    fn aggregate_status_prioritizes_failure_then_unavailability_then_pending() {
        assert!(matches!(
            aggregate_status([
                &VerificationState::Verified,
                &VerificationState::Failed,
                &VerificationState::Verified,
                &VerificationState::NotApplicable,
            ]),
            VerificationState::Failed
        ));
        assert!(matches!(
            aggregate_status([
                &VerificationState::Verified,
                &VerificationState::Unavailable,
                &VerificationState::Verified,
                &VerificationState::NotApplicable,
            ]),
            VerificationState::Unavailable
        ));
        assert!(matches!(
            aggregate_status([
                &VerificationState::Verified,
                &VerificationState::Pending,
                &VerificationState::Verified,
                &VerificationState::NotApplicable,
            ]),
            VerificationState::Pending
        ));
    }

    #[test]
    fn future_check_times_have_zero_age() {
        assert_eq!(verification_age_secs(100, 200), 0);
        assert_eq!(verification_age_secs(5_000, 1_000), 4_000);
        assert!(verification_age_secs(5_000, 1_000) > VERIFICATION_FRESHNESS_SECS);
    }
}
