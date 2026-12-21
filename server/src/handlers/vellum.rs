use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::{
    auth::AuthenticatedPublisher,
    error::{AppError, HttpResult},
    state::AppState,
    vellum::{VellumProfile, valid_did},
};

#[derive(Serialize, utoipa::ToSchema)]
pub struct VellumChoices {
    pub publication_claims_available: bool,
    pub issue_publication_claims: bool,
    pub selected_did: Option<String>,
    pub matches: Vec<VellumProfile>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectVellumProfile {
    /// Authorize a permanent public receipt for each future release.
    #[serde(default)]
    pub issue_publication_claims: bool,
    pub did: String,
}

#[derive(FromRow, PartialEq)]
struct Account {
    id: Uuid,
    provider_subject: String,
    vellum_revision: i64,
    vellum_consent: Option<Uuid>,
    vellum_did: Option<String>,
}

async fn account(db: &PgPool, publisher: Uuid) -> HttpResult<Option<Account>> {
    let mut rows = sqlx::query_as::<_, Account>(
        "SELECT i.id, i.provider_subject, i.vellum_did, i.vellum_consent, i.vellum_revision
         FROM publisher_identities i JOIN publishers p ON p.id = i.publisher_id
         WHERE i.publisher_id = $1 AND p.status = 'active' AND i.provider = 'github'
         LIMIT 2",
    )
    .bind(publisher)
    .fetch_all(db)
    .await?;
    // A registry session identifies the publisher, not which of several GitHub accounts logged in.
    Ok(if rows.len() == 1 { rows.pop() } else { None })
}

async fn current_account(
    state: &AppState,
    publisher: &AuthenticatedPublisher,
) -> HttpResult<Account> {
    account(&state.db, publisher.publisher_id)
        .await?
        .ok_or_else(|| AppError::Conflict("A single linked GitHub account is required".into()))
}

#[utoipa::path(get, path="/auth/me/vellum", security(("cookieAuth"=[])),
    responses((status=200, body=VellumChoices), (status=401), (status=403), (status=409), (status=502), (status=503)))]
pub async fn choices(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
) -> HttpResult<Json<VellumChoices>> {
    let identity = current_account(&state, &publisher).await?;
    let matches = state.vellum.profiles(&identity.provider_subject).await?;
    Ok(Json(VellumChoices {
        publication_claims_available: state.vellum_claims_enabled,
        issue_publication_claims: identity.vellum_consent.is_some(),
        selected_did: identity.vellum_did,
        matches,
    }))
}

#[utoipa::path(put, path="/auth/me/vellum", security(("cookieAuth"=[])), request_body=SelectVellumProfile,
    responses((status=200, body=VellumProfile), (status=401), (status=403), (status=409), (status=422), (status=502), (status=503)))]
pub async fn select_profile(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Json(request): Json<SelectVellumProfile>,
) -> HttpResult<Json<VellumProfile>> {
    if request.issue_publication_claims && !state.vellum_claims_enabled {
        return Err(AppError::Conflict("Publication claims are disabled".into()));
    }
    let mismatch = || AppError::UnprocessableEntity("Select a current GitHub match".into());
    if !valid_did(&request.did) {
        return Err(mismatch());
    }
    let identity = current_account(&state, &publisher).await?;
    let selected = state
        .vellum
        .profiles(&identity.provider_subject)
        .await?
        .into_iter()
        .find(|profile| profile.did == request.did)
        .ok_or_else(mismatch)?;

    // An unlink followed by reselecting the same DID must also invalidate this lookup.
    let updated = sqlx::query(
        "UPDATE publisher_identities i SET vellum_did = $1, vellum_revision = i.vellum_revision + 1,
           vellum_consent = CASE WHEN NOT $6 THEN NULL
             WHEN i.vellum_did = $1 AND i.vellum_consent IS NOT NULL THEN i.vellum_consent
             ELSE gen_random_uuid() END
         FROM publishers p WHERE p.id = i.publisher_id AND p.status = 'active'
         AND i.id = $2 AND i.publisher_id = $3 AND i.provider = 'github'
         AND i.provider_subject = $4 AND i.vellum_did IS NOT DISTINCT FROM $5
         AND i.vellum_consent IS NOT DISTINCT FROM $7 AND i.vellum_revision = $8
         AND NOT EXISTS (SELECT 1 FROM publisher_identities other
             WHERE other.publisher_id = i.publisher_id AND other.provider = 'github' AND other.id <> i.id)",
    )
    .bind(&selected.did)
    .bind(identity.id)
    .bind(publisher.publisher_id)
    .bind(identity.provider_subject)
    .bind(identity.vellum_did)
    .bind(request.issue_publication_claims)
    .bind(identity.vellum_consent)
    .bind(identity.vellum_revision)
    .execute(&state.db)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(AppError::Conflict(
            "Publisher profile changed, refresh and try again".into(),
        ));
    }
    Ok(Json(selected))
}

#[utoipa::path(delete, path="/auth/me/vellum", security(("cookieAuth"=[])),
    responses((status=204), (status=401), (status=403)))]
pub async fn clear_profile(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
) -> HttpResult<StatusCode> {
    sqlx::query(
        "UPDATE publisher_identities SET vellum_did = NULL, vellum_consent = NULL,
         vellum_revision = vellum_revision + 1 WHERE publisher_id = $1 AND provider = 'github'",
    )
    .bind(publisher.publisher_id)
    .execute(&state.db)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn hidden() -> AppError {
    AppError::NotFound("No public Vellum profile".into())
}

#[utoipa::path(get, path="/publishers/{publisher_id}/vellum", params(("publisher_id"=Uuid, Path)),
    responses((status=200, body=VellumProfile), (status=404), (status=502), (status=503)))]
pub async fn publisher_profile(
    State(state): State<AppState>,
    Path(publisher_id): Path<Uuid>,
) -> HttpResult<Json<VellumProfile>> {
    public_profile(&state, publisher_id).await
}

async fn public_profile(state: &AppState, publisher_id: Uuid) -> HttpResult<Json<VellumProfile>> {
    let identity = account(&state.db, publisher_id).await?.ok_or_else(hidden)?;
    let selected = identity.vellum_did.as_deref().ok_or_else(hidden)?;
    let profile = state
        .vellum
        .profiles(&identity.provider_subject)
        .await?
        .into_iter()
        .find(|profile| profile.did == selected)
        .ok_or_else(hidden)?;
    if account(&state.db, publisher_id).await?.as_ref() != Some(&identity) {
        return Err(hidden());
    }
    Ok(Json(profile))
}

#[utoipa::path(get, path="/namespaces/{namespace}/owner/vellum", params(("namespace"=String, Path)),
    responses((status=200, body=VellumProfile), (status=404), (status=502), (status=503)))]
pub async fn namespace_owner(
    State(state): State<AppState>,
    Path(namespace): Path<String>,
) -> HttpResult<Json<VellumProfile>> {
    let publisher = owner_id(&state.db, &namespace).await?;
    let profile = public_profile(&state, publisher).await?;
    if owner_id(&state.db, &namespace).await? != publisher {
        return Err(hidden());
    }
    Ok(profile)
}

async fn owner_id(db: &PgPool, namespace: &str) -> HttpResult<Uuid> {
    sqlx::query_scalar(
        "SELECT m.publisher_id FROM namespace_memberships m JOIN namespaces n ON n.id = m.namespace_id
         WHERE n.normalized_name = $1 AND m.role = 'owner'",
    )
    .bind(namespace)
    .fetch_optional(db)
    .await?
    .ok_or_else(hidden)
}

#[utoipa::path(get, path="/releases/{release_id}/publisher/vellum", params(("release_id"=Uuid, Path)),
    responses((status=200, body=VellumProfile), (status=404), (status=502), (status=503)))]
pub async fn release_publisher(
    State(state): State<AppState>,
    Path(release_id): Path<Uuid>,
) -> HttpResult<Json<VellumProfile>> {
    let id = sqlx::query_scalar("SELECT published_by_publisher_id FROM releases WHERE id = $1")
        .bind(release_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(hidden)?;
    public_profile(&state, id).await
}
