use axum::{
    extract::{Path, State},
    http::StatusCode,
};
use uuid::Uuid;

use crate::{
    auth::{
        AuthenticatedPublisher, NamespacePermission,
        authorization::require_namespace_permission_locked,
    },
    error::{AppError, HttpResult},
    jobs::requeue_dead_letter_in_transaction,
    publication::{audit_metadata, record_audit},
    state::AppState,
};

/// Requeue a dead-letter verification job owned by the namespace owner.
#[utoipa::path(
    post,
    path = "/verification/jobs/{job_id}/requeue",
    params(("job_id" = Uuid, Path)),
    security(("cookieAuth" = [])),
    responses((status = 204), (status = 401), (status = 403), (status = 404), (status = 409))
)]
pub async fn requeue_job(
    State(state): State<AppState>,
    publisher: AuthenticatedPublisher,
    Path(job_id): Path<Uuid>,
) -> HttpResult<StatusCode> {
    let mut transaction = state.db.begin().await.map_err(AppError::from)?;
    let namespace_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT packages.namespace_id
         FROM verification_jobs
         INNER JOIN deployment_references ON deployment_references.id = verification_jobs.deployment_reference_id
         INNER JOIN releases ON releases.id = deployment_references.release_id
         INNER JOIN packages ON packages.id = releases.package_id
         WHERE verification_jobs.id = $1",
    )
    .bind(job_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let namespace_id = namespace_id
        .ok_or_else(|| AppError::NotFound("verification job was not found".to_string()))?;

    require_namespace_permission_locked(
        &mut transaction,
        publisher.publisher_id,
        namespace_id,
        NamespacePermission::ManageMembers,
    )
    .await?;
    requeue_dead_letter_in_transaction(&mut transaction, job_id).await?;
    record_audit(
        &mut transaction,
        publisher.publisher_id,
        "verification_job_requeued",
        "verification_job",
        job_id.to_string(),
        audit_metadata(&format!("verification-job/{job_id}")),
    )
    .await?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok(StatusCode::NO_CONTENT)
}
