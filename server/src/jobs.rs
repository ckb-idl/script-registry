//! Durable verification-job scheduling and lease lifecycle.
//!
//! This module keeps RPC observation separate from scheduling. A worker claims
//! a job, calls the bounded RPC observer, then uses `complete_with_evidence` to
//! persist immutable claim snapshots and completion under the same lease.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use thiserror::Error;
use uuid::Uuid;

use crate::error::{AppError, HttpResult};
use crate::verification::{CellStatus, DeploymentEvidence, ObservationState};

#[derive(Debug, Clone, FromRow)]
pub struct VerificationJob {
    pub id: Uuid,
    pub deployment_reference_id: Uuid,
    pub state: String,
    pub available_at: DateTime<Utc>,
    pub worker_id: Option<String>,
    pub lease_token: Option<Uuid>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub attempt_count: i32,
    pub failed_attempts: i32,
    pub last_error_code: Option<String>,
    pub last_error_message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct JobLease {
    pub job: VerificationJob,
    pub lease_token: Uuid,
    pub attempt_number: i32,
}

/// A registry-issued IDL binding claim to persist with deployment evidence.
/// The interface artifact belongs to the same release as the deployment.
#[derive(Debug, Clone)]
pub struct IdlBindingClaim {
    pub interface_artifact_id: Uuid,
    pub status: String,
    pub evidence: serde_json::Value,
}

#[derive(Debug, Clone)]
pub enum JobOutcome {
    Succeeded,
    Poll {
        available_at: DateTime<Utc>,
        code: String,
    },
    Retry {
        available_at: DateTime<Utc>,
        code: String,
        message: String,
    },
    Failed {
        code: String,
        message: String,
    },
    DeadLetter {
        code: String,
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum JobError {
    #[error("job lease is stale or no longer owned by this worker")]
    StaleLease,
    #[error("job is not eligible for requeue")]
    NotDeadLetter,
}

impl From<JobError> for AppError {
    fn from(value: JobError) -> Self {
        match value {
            JobError::StaleLease => AppError::Conflict(value.to_string()),
            JobError::NotDeadLetter => AppError::Conflict(value.to_string()),
        }
    }
}

/// Insert one logical job per deployment. Safe to call from the same database
/// transaction as the deployment insert. Replays return the existing job ID.
pub async fn enqueue_deployment_verification(
    transaction: &mut Transaction<'_, Postgres>,
    deployment_reference_id: Uuid,
) -> HttpResult<Uuid> {
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO verification_jobs (deployment_reference_id) VALUES ($1) \
         ON CONFLICT (deployment_reference_id) DO NOTHING RETURNING id",
    )
    .bind(deployment_reference_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(AppError::from)?;
    if let Some(id) = inserted {
        return Ok(id);
    }
    sqlx::query_scalar("SELECT id FROM verification_jobs WHERE deployment_reference_id = $1")
        .bind(deployment_reference_id)
        .fetch_one(&mut **transaction)
        .await
        .map_err(AppError::from)
}

/// Atomically claim the oldest eligible job. Expired leases become claimable,
/// which recovers work after a worker crash without a separate sweeper.
pub async fn claim_next(
    pool: &PgPool,
    worker_id: &str,
    lease_duration: Duration,
) -> HttpResult<Option<JobLease>> {
    claim_next_for_network(pool, worker_id, lease_duration, None).await
}

/// Claim work only for a configured network when a worker is network-scoped.
/// The legacy unscoped wrapper remains useful for administrative/test callers.
pub async fn claim_next_for_network(
    pool: &PgPool,
    worker_id: &str,
    lease_duration: Duration,
    network_slug: Option<&str>,
) -> HttpResult<Option<JobLease>> {
    if worker_id.trim().is_empty() || worker_id.len() > 128 || lease_duration.is_zero() {
        return Err(AppError::Config(
            "verification worker identity and lease duration are invalid".to_string(),
        ));
    }
    let seconds = i64::try_from(lease_duration.as_secs())
        .map_err(|_| AppError::Config("verification lease duration is too large".to_string()))?;
    if seconds == 0 {
        return Err(AppError::Config(
            "verification lease duration must be at least one second".to_string(),
        ));
    }
    let mut transaction = pool.begin().await.map_err(AppError::from)?;
    let job: Option<VerificationJob> = sqlx::query_as(
        r#"WITH candidate AS (
             SELECT id FROM verification_jobs
             WHERE (
                 (state IN ('queued', 'retry_wait') AND available_at <= now())
                 OR (state = 'running' AND lease_expires_at <= now())
             )
             AND ($3::text IS NULL OR EXISTS (
                 SELECT 1
                 FROM deployment_references
                 INNER JOIN networks ON networks.id = deployment_references.network_id
                 WHERE deployment_references.id = verification_jobs.deployment_reference_id
                   AND networks.slug = $3
             ))
             ORDER BY available_at, id
             FOR UPDATE SKIP LOCKED LIMIT 1
         )
         UPDATE verification_jobs AS jobs
         SET state = 'running', worker_id = $1, lease_token = gen_random_uuid(),
             lease_expires_at = now() + ($2 * interval '1 second'),
             attempt_count = jobs.attempt_count + 1, updated_at = now()
         FROM candidate
         WHERE jobs.id = candidate.id
         RETURNING jobs.id, jobs.deployment_reference_id, jobs.state::text,
             jobs.available_at, jobs.worker_id, jobs.lease_token, jobs.lease_expires_at,
             jobs.attempt_count, jobs.failed_attempts, jobs.last_error_code,
             jobs.last_error_message"#,
    )
    .bind(worker_id)
    .bind(seconds)
    .bind(network_slug)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    let Some(job) = job else {
        transaction.commit().await.map_err(AppError::from)?;
        return Ok(None);
    };
    let lease_token = job.lease_token.ok_or_else(|| {
        AppError::ServiceUnavailable("claimed verification job has no lease token".to_string())
    })?;
    let attempt_number = job.attempt_count;
    // A reclaimed lease belongs to a new attempt. Close the abandoned attempt
    // before recording its replacement so durable history reflects the worker
    // interruption instead of leaving two attempts running forever.
    sqlx::query(
        "UPDATE verification_job_attempts \
         SET state = 'failed'::verification_attempt_state, finished_at = now(), \
             outcome_code = 'lease_expired', error_message = 'lease expired before completion' \
         WHERE job_id = $1 AND state = 'running'::verification_attempt_state",
    )
    .bind(job.id)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    sqlx::query(
        "INSERT INTO verification_job_attempts (job_id, attempt_number, state) \
         VALUES ($1, $2, 'running')",
    )
    .bind(job.id)
    .bind(attempt_number)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    transaction.commit().await.map_err(AppError::from)?;
    Ok(Some(JobLease {
        job,
        lease_token,
        attempt_number,
    }))
}

/// Requeue successful jobs whose latest registry evidence has expired. The
/// claims remain immutable; the next worker pass appends a fresh observation.
pub async fn schedule_stale_revalidations(pool: &PgPool, network_slug: &str) -> HttpResult<u64> {
    let updated = sqlx::query(
        r#"WITH latest_claims AS (
             SELECT DISTINCT ON (claims.deployment_reference_id, claims.claim_type)
                    claims.deployment_reference_id, claims.expires_at, claims.recorded_at
             FROM verification_claims AS claims
             INNER JOIN deployment_references AS deployments
                 ON deployments.id = claims.deployment_reference_id
             INNER JOIN networks
                 ON networks.id = deployments.network_id
             WHERE claims.issuer = 'registry'::verification_claim_issuer
               AND claims.deployment_reference_id IS NOT NULL
               AND networks.slug = $1
             ORDER BY claims.deployment_reference_id, claims.claim_type,
                      claims.recorded_at DESC, claims.id DESC
         ), stale_deployments AS (
             SELECT deployment_reference_id
             FROM latest_claims
             GROUP BY deployment_reference_id
             HAVING bool_or(
                 COALESCE(expires_at <= now(), recorded_at <= now() - interval '1 hour')
             )
         )
         UPDATE verification_jobs AS jobs
         SET state = 'queued'::verification_job_state,
             available_at = now(),
             failed_attempts = 0,
             last_error_code = NULL,
             last_error_message = NULL,
             completed_at = NULL,
             updated_at = now()
         FROM stale_deployments
         WHERE jobs.deployment_reference_id = stale_deployments.deployment_reference_id
           AND jobs.state = 'succeeded'::verification_job_state"#,
    )
    .bind(network_slug)
    .execute(pool)
    .await
    .map_err(AppError::from)?;
    Ok(updated.rows_affected())
}

/// Complete an attempt only when its lease token still owns the job. This is
/// the fencing check that prevents an expired worker from publishing stale data.
pub async fn complete(pool: &PgPool, lease: &JobLease, outcome: JobOutcome) -> HttpResult<()> {
    let (job_state, attempt_state, available_at, code, message, completed) = match outcome {
        JobOutcome::Succeeded => ("succeeded", "succeeded", None, None, None, true),
        JobOutcome::Poll { available_at, code } => (
            "queued",
            "poll_wait",
            Some(available_at),
            Some(code),
            None,
            false,
        ),
        JobOutcome::Retry {
            available_at,
            code,
            message,
        } => (
            "retry_wait",
            "retry_wait",
            Some(available_at),
            Some(code),
            Some(message),
            false,
        ),
        JobOutcome::Failed { code, message } => {
            ("failed", "failed", None, Some(code), Some(message), true)
        }
        JobOutcome::DeadLetter { code, message } => (
            "dead_letter",
            "dead_letter",
            None,
            Some(code),
            Some(message),
            true,
        ),
    };
    let mut transaction = pool.begin().await.map_err(AppError::from)?;
    let updated = sqlx::query(
        r#"UPDATE verification_jobs
           SET state = $1::verification_job_state,
               available_at = COALESCE($2, available_at),
               failed_attempts = failed_attempts + CASE WHEN $3::verification_attempt_state IN ('retry_wait', 'dead_letter') THEN 1 ELSE 0 END,
               last_error_code = $4, last_error_message = $5,
               worker_id = NULL, lease_token = NULL, lease_expires_at = NULL,
               completed_at = CASE WHEN $6 THEN now() ELSE NULL END, updated_at = now()
           WHERE id = $7 AND state = 'running'::verification_job_state AND lease_token = $8"#,
    )
    .bind(job_state)
    .bind(available_at)
    .bind(attempt_state)
    .bind(code.as_deref())
    .bind(message.as_deref())
    .bind(completed)
    .bind(lease.job.id)
    .bind(lease.lease_token)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    if updated.rows_affected() != 1 {
        return Err(JobError::StaleLease.into());
    }
    sqlx::query(
        r#"UPDATE verification_job_attempts
           SET state = $1::verification_attempt_state,
               finished_at = now(), outcome_code = $2, error_message = $3
           WHERE job_id = $4 AND attempt_number = $5
             AND state = 'running'::verification_attempt_state"#,
    )
    .bind(attempt_state)
    .bind(code.as_deref())
    .bind(message.as_deref())
    .bind(lease.job.id)
    .bind(lease.attempt_number)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    transaction.commit().await.map_err(AppError::from)
}

/// Atomically records the inclusion, identity, and liveness snapshots produced
/// by the RPC observer and applies the supplied job outcome. A stale lease
/// cannot insert claims or mutate scheduling state.
pub async fn complete_with_evidence(
    pool: &PgPool,
    lease: &JobLease,
    evidence: &DeploymentEvidence,
    outcome: JobOutcome,
) -> HttpResult<()> {
    complete_with_evidence_and_binding(pool, lease, evidence, outcome, None, &[]).await
}

/// Persist evidence and optionally link each newly inserted claim to the
/// previous claim of the same type. Historical claims are never updated.
pub async fn complete_with_evidence_and_supersession(
    pool: &PgPool,
    lease: &JobLease,
    evidence: &DeploymentEvidence,
    outcome: JobOutcome,
    superseded_claims: &[(String, Uuid)],
) -> HttpResult<()> {
    complete_with_evidence_and_binding(pool, lease, evidence, outcome, None, superseded_claims)
        .await
}

/// Persist deployment evidence and an optional IDL-binding claim atomically.
/// Historical claims are immutable; a replacement may link to the previous
/// claim of the same type through `superseded_claims`.
pub async fn complete_with_evidence_and_binding(
    pool: &PgPool,
    lease: &JobLease,
    evidence: &DeploymentEvidence,
    outcome: JobOutcome,
    idl_binding: Option<&IdlBindingClaim>,
    superseded_claims: &[(String, Uuid)],
) -> HttpResult<()> {
    let evidence_json = serde_json::to_value(evidence)
        .map_err(|error| AppError::InternalServerError(error.to_string()))?;
    let mut transaction = pool.begin().await.map_err(AppError::from)?;
    let deployment_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT deployment_reference_id FROM verification_jobs \
         WHERE id = $1 AND state = 'running'::verification_job_state AND lease_token = $2 \
         FOR UPDATE",
    )
    .bind(lease.job.id)
    .bind(lease.lease_token)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?
    .ok_or(JobError::StaleLease)?;
    if deployment_id != lease.job.deployment_reference_id {
        return Err(JobError::StaleLease.into());
    }
    let release_id =
        sqlx::query_scalar::<_, Uuid>("SELECT release_id FROM deployment_references WHERE id = $1")
            .bind(deployment_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(AppError::from)?;

    let (job_state, attempt_state, available_at, code, message, completed) = match outcome {
        JobOutcome::Succeeded => ("succeeded", "succeeded", None, None, None, true),
        JobOutcome::Poll { available_at, code } => (
            "queued",
            "poll_wait",
            Some(available_at),
            Some(code),
            None,
            false,
        ),
        JobOutcome::Retry {
            available_at,
            code,
            message,
        } => (
            "retry_wait",
            "retry_wait",
            Some(available_at),
            Some(code),
            Some(message),
            false,
        ),
        JobOutcome::Failed { code, message } => {
            ("failed", "failed", None, Some(code), Some(message), true)
        }
        JobOutcome::DeadLetter { code, message } => (
            "dead_letter",
            "dead_letter",
            None,
            Some(code),
            Some(message),
            true,
        ),
    };

    for (claim_type, status) in claim_statuses(evidence) {
        let supersedes_claim_id = superseded_claims
            .iter()
            .find(|(previous_type, _)| previous_type == claim_type)
            .map(|(_, claim_id)| *claim_id);
        let inserted_claim_id: Uuid = sqlx::query_scalar(
            "INSERT INTO verification_claims \
             (release_id, deployment_reference_id, claim_type, status, issuer, evidence, observed_at, expires_at, supersedes_claim_id) \
             VALUES ($1, $2, $3::verification_claim_type, $4::verification_claim_status, 'registry', $5, to_timestamp($6::double precision), to_timestamp($6::double precision) + ($7 * interval '1 second'), $8) \
             RETURNING id",
        )
        .bind(release_id)
        .bind(deployment_id)
        .bind(claim_type)
        .bind(status)
        .bind(&evidence_json)
        .bind(i64::try_from(evidence.observed_at_unix_secs).unwrap_or(i64::MAX))
        .bind(i64::try_from(crate::read::VERIFICATION_FRESHNESS_SECS).unwrap_or(i64::MAX))
        .bind(supersedes_claim_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(AppError::from)?;
        if let Some(previous_claim_id) = supersedes_claim_id {
            sqlx::query(
                "INSERT INTO audit_events (action, subject_type, subject_ref, metadata) \
                 VALUES ('verification_claim_superseded', 'verification_claim', $1, $2)",
            )
            .bind(inserted_claim_id.to_string())
            .bind(serde_json::json!({
                "supersedes_claim_id": previous_claim_id,
                "reason": "reorg",
            }))
            .execute(&mut *transaction)
            .await
            .map_err(AppError::from)?;
        }
    }
    if let Some(binding) = idl_binding {
        let claim_type = "idl_binding";
        let supersedes_claim_id = superseded_claims
            .iter()
            .find(|(previous_type, _)| previous_type == claim_type)
            .map(|(_, claim_id)| *claim_id);
        let inserted_claim_id: Uuid = sqlx::query_scalar(
            "INSERT INTO verification_claims \
             (release_id, deployment_reference_id, interface_artifact_id, claim_type, status, issuer, evidence, observed_at, expires_at, supersedes_claim_id) \
             VALUES ($1, $2, $3, 'idl_binding'::verification_claim_type, $4::verification_claim_status, 'registry', $5, to_timestamp($6::double precision), to_timestamp($6::double precision) + ($7 * interval '1 second'), $8) \
             RETURNING id",
        )
        .bind(release_id)
        .bind(deployment_id)
        .bind(binding.interface_artifact_id)
        .bind(&binding.status)
        .bind(&binding.evidence)
        .bind(i64::try_from(evidence.observed_at_unix_secs).unwrap_or(i64::MAX))
        .bind(i64::try_from(crate::read::VERIFICATION_FRESHNESS_SECS).unwrap_or(i64::MAX))
        .bind(supersedes_claim_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(AppError::from)?;
        if let Some(previous_claim_id) = supersedes_claim_id {
            sqlx::query(
                "INSERT INTO audit_events (action, subject_type, subject_ref, metadata) \
                 VALUES ('verification_claim_superseded', 'verification_claim', $1, $2)",
            )
            .bind(inserted_claim_id.to_string())
            .bind(serde_json::json!({
                "supersedes_claim_id": previous_claim_id,
                "reason": "reorg",
            }))
            .execute(&mut *transaction)
            .await
            .map_err(AppError::from)?;
        }
    }
    let audit_metadata = if let Some(binding) = idl_binding {
        serde_json::json!({
            "deployment_evidence": evidence_json,
            "idl_binding": binding.evidence,
        })
    } else {
        evidence_json.clone()
    };
    sqlx::query(
        "INSERT INTO audit_events (action, subject_type, subject_ref, metadata) \
         VALUES ('verification_claim_recorded', 'deployment_reference', $1, $2)",
    )
    .bind(deployment_id.to_string())
    .bind(audit_metadata)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;

    let updated = sqlx::query(
        "UPDATE verification_jobs SET state = $1::verification_job_state, \
         available_at = COALESCE($2, available_at), \
         failed_attempts = failed_attempts + CASE WHEN $3::verification_attempt_state IN ('retry_wait', 'dead_letter') THEN 1 ELSE 0 END, \
         last_error_code = $4, last_error_message = $5, worker_id = NULL, \
         lease_token = NULL, lease_expires_at = NULL, \
         completed_at = CASE WHEN $6 THEN now() ELSE NULL END, updated_at = now() \
         WHERE id = $7 AND state = 'running'::verification_job_state AND lease_token = $8",
    )
    .bind(job_state)
    .bind(available_at)
    .bind(attempt_state)
    .bind(code.as_deref())
    .bind(message.as_deref())
    .bind(completed)
    .bind(lease.job.id)
    .bind(lease.lease_token)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    if updated.rows_affected() != 1 {
        return Err(JobError::StaleLease.into());
    }
    sqlx::query(
        "UPDATE verification_job_attempts SET state = $1::verification_attempt_state, \
         finished_at = now(), outcome_code = $2, error_message = $3 \
         WHERE job_id = $4 AND attempt_number = $5 AND state = 'running'::verification_attempt_state",
    )
    .bind(attempt_state)
    .bind(code.as_deref())
    .bind(message.as_deref())
    .bind(lease.job.id)
    .bind(lease.attempt_number)
    .execute(&mut *transaction)
    .await
    .map_err(AppError::from)?;
    transaction.commit().await.map_err(AppError::from)
}

/// Convert an observation into the scheduling outcome that should accompany
/// its atomic evidence write. Pending, unavailable, and reorg views remain
/// eligible for another observation; terminal views finish the attempt.
pub fn outcome_for_evidence(
    evidence: &DeploymentEvidence,
    available_at: DateTime<Utc>,
) -> JobOutcome {
    if matches!(
        evidence.state,
        ObservationState::Confirmed | ObservationState::Spent
    ) && evidence.failure.as_ref().is_some_and(|failure| {
        matches!(
            failure.code.as_str(),
            "executable_mismatch" | "script_identity_mismatch"
        )
    }) {
        let failure = evidence.failure.as_ref().expect("checked above");
        return JobOutcome::Failed {
            code: failure.code.clone(),
            message: failure.message.clone(),
        };
    }
    match evidence.state {
        ObservationState::Pending => JobOutcome::Poll {
            available_at,
            code: evidence
                .failure
                .as_ref()
                .map(|failure| failure.code.clone())
                .unwrap_or_else(|| "pending".into()),
        },
        ObservationState::Unavailable | ObservationState::Reorged => JobOutcome::Retry {
            available_at,
            code: evidence
                .failure
                .as_ref()
                .map(|failure| failure.code.clone())
                .unwrap_or_else(|| "observation_unavailable".into()),
            message: evidence
                .failure
                .as_ref()
                .map(|failure| failure.message.clone())
                .unwrap_or_else(|| "observation must be retried".into()),
        },
        ObservationState::Included => JobOutcome::Poll {
            available_at,
            code: "awaiting_confirmations".into(),
        },
        ObservationState::Confirmed | ObservationState::Spent | ObservationState::Failed => {
            JobOutcome::Succeeded
        }
    }
}

fn claim_statuses(evidence: &DeploymentEvidence) -> [(&'static str, &'static str); 3] {
    let inclusion = match evidence.state {
        ObservationState::Confirmed | ObservationState::Spent => "verified",
        ObservationState::Included | ObservationState::Pending | ObservationState::Unavailable => {
            "unavailable"
        }
        ObservationState::Failed | ObservationState::Reorged => "failed",
    };
    let identity = if evidence.failure.as_ref().is_some_and(|failure| {
        matches!(
            failure.code.as_str(),
            "executable_mismatch" | "script_identity_mismatch"
        )
    }) {
        "failed"
    } else if evidence.observed_code_hash.is_some() {
        "verified"
    } else {
        "unavailable"
    };
    let liveness = match evidence.cell_status {
        Some(CellStatus::Live) => "verified",
        Some(CellStatus::Dead) => "failed",
        Some(CellStatus::Unknown) | None => "unavailable",
    };
    [
        ("deployment_inclusion", inclusion),
        ("deployment_identity", identity),
        ("deployment_liveness", liveness),
    ]
}

/// Explicit operator recovery for exhausted jobs. The HTTP handler supplies
/// namespace-owner authorization and records the audit event in its transaction.
pub async fn requeue_dead_letter(pool: &PgPool, job_id: Uuid) -> HttpResult<()> {
    let mut transaction = pool.begin().await.map_err(AppError::from)?;
    requeue_dead_letter_in_transaction(&mut transaction, job_id).await?;
    transaction.commit().await.map_err(AppError::from)
}

/// Requeue a dead-letter job inside a caller-owned transaction. The caller is
/// responsible for authorization and audit recording before committing.
pub async fn requeue_dead_letter_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
) -> HttpResult<()> {
    let updated = sqlx::query(
        r#"UPDATE verification_jobs
           SET state = 'queued', available_at = now(),
               worker_id = NULL, lease_token = NULL, lease_expires_at = NULL,
               failed_attempts = 0, last_error_code = NULL, last_error_message = NULL,
               completed_at = NULL, updated_at = now()
           WHERE id = $1 AND state = 'dead_letter'::verification_job_state"#,
    )
    .bind(job_id)
    .execute(&mut **transaction)
    .await
    .map_err(AppError::from)?;
    if updated.rows_affected() != 1 {
        return Err(JobError::NotDeadLetter.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    fn evidence(
        state: ObservationState,
        cell_status: Option<CellStatus>,
        failure: Option<&str>,
    ) -> DeploymentEvidence {
        DeploymentEvidence {
            schema_version: 1,
            network: "ckb_testnet".into(),
            network_genesis_hash: crate::verification::Hash32([1; 32]),
            transaction_hash: crate::verification::Hash32([2; 32]),
            output_index: 0,
            executable_artifact_sha256: crate::verification::Hash32([9; 32]),
            state,
            observed_block: None,
            observed_tip: None,
            confirmation_count: 0,
            required_confirmations: NonZeroU64::new(1).unwrap(),
            observed_code_hash: failure
                .is_none()
                .then_some(crate::verification::Hash32([3; 32])),
            observed_hash_type: None,
            cell_status,
            spent_by_transaction_hash: None,
            observed_at_unix_secs: 1,
            checked_at_unix_secs: 1,
            rpc_endpoint_identifier: "test".into(),
            worker_version: "test".into(),
            failure: failure.map(|code| crate::verification::VerificationFailure {
                code: code.into(),
                message: "test".into(),
            }),
        }
    }

    #[test]
    fn claim_statuses_keep_liveness_independent_from_inclusion() {
        assert_eq!(
            claim_statuses(&evidence(
                ObservationState::Confirmed,
                Some(CellStatus::Live),
                None
            )),
            [
                ("deployment_inclusion", "verified"),
                ("deployment_identity", "verified"),
                ("deployment_liveness", "verified"),
            ]
        );
        assert_eq!(
            claim_statuses(&evidence(
                ObservationState::Spent,
                Some(CellStatus::Dead),
                None
            )),
            [
                ("deployment_inclusion", "verified"),
                ("deployment_identity", "verified"),
                ("deployment_liveness", "failed"),
            ]
        );
        assert_eq!(
            claim_statuses(&evidence(
                ObservationState::Failed,
                Some(CellStatus::Live),
                Some("executable_mismatch")
            ),)[1],
            ("deployment_identity", "failed")
        );
        assert_eq!(
            claim_statuses(&evidence(
                ObservationState::Included,
                Some(CellStatus::Live),
                None
            )),
            [
                ("deployment_inclusion", "unavailable"),
                ("deployment_identity", "verified"),
                ("deployment_liveness", "verified"),
            ]
        );
        assert_eq!(
            claim_statuses(&evidence(
                ObservationState::Confirmed,
                Some(CellStatus::Live),
                Some("executable_mismatch"),
            )),
            [
                ("deployment_inclusion", "verified"),
                ("deployment_identity", "failed"),
                ("deployment_liveness", "verified"),
            ]
        );
    }

    #[test]
    fn included_observations_poll_until_confirmed() {
        let available_at = Utc::now();
        assert!(matches!(
            outcome_for_evidence(
                &evidence(ObservationState::Included, Some(CellStatus::Live), None),
                available_at,
            ),
            JobOutcome::Poll { code, .. } if code == "awaiting_confirmations"
        ));
        assert!(matches!(
            outcome_for_evidence(
                &evidence(
                    ObservationState::Included,
                    Some(CellStatus::Live),
                    Some("executable_mismatch"),
                ),
                available_at,
            ),
            JobOutcome::Poll { code, .. } if code == "awaiting_confirmations"
        ));
        assert!(matches!(
            outcome_for_evidence(
                &evidence(
                    ObservationState::Confirmed,
                    Some(CellStatus::Live),
                    Some("executable_mismatch"),
                ),
                available_at,
            ),
            JobOutcome::Failed { code, .. } if code == "executable_mismatch"
        ));
    }
}
