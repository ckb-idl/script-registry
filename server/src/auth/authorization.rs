//! Namespace authorization policy shared by publication handlers.

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{
    auth::NamespacePermission,
    error::{AppError, HttpResult},
};

/// Requires an active publisher to hold the membership role necessary for a
/// namespace operation. The query checks publisher status directly so an
/// authorization call remains safe even if a caller did not use the session
/// extractor first.
pub async fn require_namespace_permission(
    database: &PgPool,
    publisher_id: Uuid,
    namespace_id: Uuid,
    permission: NamespacePermission,
) -> HttpResult<()> {
    let role: Option<String> = sqlx::query_scalar(
        "SELECT namespace_memberships.role::text \
         FROM namespace_memberships \
         INNER JOIN publishers ON publishers.id = namespace_memberships.publisher_id \
         WHERE namespace_memberships.namespace_id = $1 \
           AND namespace_memberships.publisher_id = $2 \
           AND publishers.status = 'active'::publisher_status",
    )
    .bind(namespace_id)
    .bind(publisher_id)
    .fetch_optional(database)
    .await
    .map_err(AppError::from)?;

    if role.is_some_and(|role| permission.is_granted_by(&role)) {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "publisher is not authorized for this namespace operation".to_string(),
        ))
    }
}

/// Transaction-scoped authorization for publication writes. The membership row
/// remains key-shared until commit, so a revocation cannot acknowledge success
/// while an earlier authorized mutation is still in flight.
pub async fn require_namespace_permission_locked(
    transaction: &mut Transaction<'_, Postgres>,
    publisher_id: Uuid,
    namespace_id: Uuid,
    permission: NamespacePermission,
) -> HttpResult<()> {
    let role: Option<String> = sqlx::query_scalar(
        "SELECT namespace_memberships.role::text FROM namespace_memberships \
         INNER JOIN publishers ON publishers.id = namespace_memberships.publisher_id \
         WHERE namespace_memberships.namespace_id = $1 \
           AND namespace_memberships.publisher_id = $2 \
           AND publishers.status = 'active'::publisher_status \
         FOR KEY SHARE OF namespace_memberships",
    )
    .bind(namespace_id)
    .bind(publisher_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(AppError::from)?;

    if role.is_some_and(|role| permission.is_granted_by(&role)) {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "publisher is not authorized for this namespace operation".to_string(),
        ))
    }
}
