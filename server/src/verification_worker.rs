//! Worker-side database loading and verification orchestration helpers.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use sqlx::{FromRow, PgPool};
use tokio::{task::JoinSet, time::interval};
use uuid::Uuid;

use crate::{
    artifacts::ArtifactService,
    config::CkbNetworkConfig,
    error::{AppError, HttpResult},
    jobs::{JobOutcome, claim_next, complete, complete_with_evidence, outcome_for_evidence},
    rpc::{CkbRpcClient, DeploymentTarget, RpcError, observe_deployment},
    telemetry::shutdown_signal,
    verification::retry::{AttemptOutcome, FailureClass, RetryDecision, RetryPolicy},
    verification::{Hash32, HashType},
};

#[derive(Debug, Clone, FromRow)]
struct VerificationWorkRow {
    network: String,
    network_genesis_hash: Vec<u8>,
    transaction_hash: Vec<u8>,
    output_index: i64,
    hash_type: String,
    declared_code_hash: Vec<u8>,
    executable_artifact_sha256: Vec<u8>,
}

/// Load one queued deployment's immutable declaration and executable identity.
/// Legacy references with a NULL executable artifact are intentionally excluded.
pub async fn load_verification_work(
    pool: &PgPool,
    deployment_reference_id: Uuid,
) -> HttpResult<DeploymentTarget> {
    let row = sqlx::query_as::<_, VerificationWorkRow>(
        "SELECT networks.slug AS network, \
                networks.genesis_hash AS network_genesis_hash, \
                deployments.transaction_hash, \
                deployments.output_index, \
                deployments.declared_hash_type::text AS hash_type, \
                deployments.declared_code_hash, \
                artifacts.sha256 AS executable_artifact_sha256 \
         FROM deployment_references AS deployments \
         INNER JOIN networks ON networks.id = deployments.network_id \
         INNER JOIN release_artifacts AS attachments \
             ON attachments.id = deployments.executable_artifact_id \
            AND attachments.release_id = deployments.release_id \
            AND attachments.role = 'executable' \
         INNER JOIN artifacts \
             ON artifacts.sha256 = attachments.artifact_sha256 \
            AND artifacts.kind = 'executable' \
         WHERE deployments.id = $1",
    )
    .bind(deployment_reference_id)
    .fetch_optional(pool)
    .await
    .map_err(AppError::from)?
    .ok_or_else(|| {
        AppError::NotFound(format!(
            "verifiable deployment work was not found for {deployment_reference_id}"
        ))
    })?;

    Ok(DeploymentTarget {
        network: row.network,
        network_genesis_hash: fixed_hash("network genesis hash", row.network_genesis_hash)?,
        transaction_hash: fixed_hash("transaction hash", row.transaction_hash)?,
        output_index: u32::try_from(row.output_index).map_err(|_| {
            AppError::ServiceUnavailable(
                "deployment output index does not fit in a 32-bit index".to_string(),
            )
        })?,
        hash_type: parse_hash_type(&row.hash_type)?,
        declared_code_hash: fixed_hash("declared code hash", row.declared_code_hash)?,
        executable_artifact_sha256: fixed_hash(
            "executable artifact SHA-256",
            row.executable_artifact_sha256,
        )?,
    })
}

fn fixed_hash(field: &str, bytes: Vec<u8>) -> Result<Hash32, AppError> {
    let bytes = <[u8; 32]>::try_from(bytes).map_err(|_| {
        AppError::ServiceUnavailable(format!("stored {field} is not exactly 32 bytes"))
    })?;
    Ok(Hash32(bytes))
}

fn parse_hash_type(value: &str) -> Result<HashType, AppError> {
    match value {
        "data" => Ok(HashType::Data),
        "data1" => Ok(HashType::Data1),
        "data2" => Ok(HashType::Data2),
        "type" => Ok(HashType::Type),
        other => Err(AppError::ServiceUnavailable(format!(
            "deployment has unsupported CKB hash type '{other}'"
        ))),
    }
}

#[derive(Clone)]
pub struct VerificationWorker {
    pool: PgPool,
    artifacts: Arc<ArtifactService>,
    rpc: Arc<CkbRpcClient>,
    network: CkbNetworkConfig,
    worker_id: String,
    lease_duration: Duration,
    max_concurrency: usize,
    retry_policy: RetryPolicy,
}

impl VerificationWorker {
    pub fn new(
        pool: PgPool,
        artifacts: Arc<ArtifactService>,
        rpc: Arc<CkbRpcClient>,
        network: CkbNetworkConfig,
        worker_id: String,
        lease_duration: Duration,
        max_concurrency: usize,
    ) -> HttpResult<Self> {
        if worker_id.trim().is_empty() || worker_id.len() > 128 {
            return Err(AppError::Config(
                "verification worker identity must contain between 1 and 128 characters"
                    .to_string(),
            ));
        }
        if lease_duration.is_zero() || max_concurrency == 0 {
            return Err(AppError::Config(
                "verification worker lease and concurrency settings are invalid".to_string(),
            ));
        }
        let retry_policy = RetryPolicy::try_from(&network).map_err(|error| {
            AppError::Config(format!("verification retry policy is invalid: {error}"))
        })?;

        Ok(Self {
            pool,
            artifacts,
            rpc,
            network,
            worker_id,
            lease_duration,
            max_concurrency,
            retry_policy,
        })
    }

    pub async fn run(self) -> HttpResult<()> {
        let mut ticker = interval(self.network.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);

        tracing::info!(
            worker_id = %self.worker_id,
            "verification worker started"
        );

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    tracing::info!("verification worker shutting down");
                    break;
                }

                _ = ticker.tick() => {
                    self.drain_available_jobs().await?;
                }
            }
        }

        Ok(())
    }

    /// Process currently available jobs once. This is used by integration
    /// tests and is also useful for a supervised one-shot worker invocation.
    pub async fn run_once(&self) -> HttpResult<()> {
        self.drain_available_jobs().await
    }

    async fn drain_available_jobs(&self) -> HttpResult<()> {
        let mut tasks = JoinSet::new();
        loop {
            while tasks.len() < self.max_concurrency {
                let Some(lease) =
                    claim_next(&self.pool, &self.worker_id, self.lease_duration).await?
                else {
                    break;
                };
                let worker = self.clone();
                tasks.spawn(async move { worker.process_claimed(lease).await });
            }

            if tasks.is_empty() {
                break;
            }

            let result = tasks
                .join_next()
                .await
                .expect("worker task set is nonempty");
            result.map_err(|error| {
                AppError::ServiceUnavailable(format!("verification task panicked: {error}"))
            })??;
        }

        Ok(())
    }

    async fn process_claimed(&self, lease: crate::jobs::JobLease) -> HttpResult<()> {
        if let Err(error) = self.process_lease(lease.clone()).await {
            tracing::error!(
                job_id = %lease.job.id,
                deployment_id = %lease.job.deployment_reference_id,
                error = %error,
                "verification attempt failed"
            );
            let outcome = self.outcome_for_app_error(&lease, &error);
            complete(&self.pool, &lease, outcome).await?;
        }
        Ok(())
    }

    async fn process_lease(&self, lease: crate::jobs::JobLease) -> HttpResult<()> {
        let work = load_verification_work(&self.pool, lease.job.deployment_reference_id).await?;

        let executable = self
            .artifacts
            .retrieve(work.executable_artifact_sha256.0)
            .await
            .map_err(|error| {
                AppError::ServiceUnavailable(format!("executable artifact unavailable: {error}"))
            })?;

        let target = DeploymentTarget {
            network: work.network,
            network_genesis_hash: work.network_genesis_hash,
            transaction_hash: work.transaction_hash,
            output_index: work.output_index,
            hash_type: work.hash_type,
            declared_code_hash: work.declared_code_hash,
            executable_artifact_sha256: work.executable_artifact_sha256.into(),
        };

        match observe_deployment(
            &self.rpc,
            &target,
            &executable.bytes,
            self.network.required_confirmations,
            crate::rpc::unix_now(),
            env!("CARGO_PKG_VERSION"),
        )
        .await
        {
            Ok(evidence) => {
                let next_check = Utc::now()
                    + chrono::Duration::from_std(self.network.poll_interval)
                        .expect("poll interval fits chrono");

                let outcome = outcome_for_evidence(&evidence, next_check);

                complete_with_evidence(&self.pool, &lease, &evidence, outcome).await
            }

            Err(error) => {
                let outcome = self.outcome_for_rpc_error(&lease, &error);
                complete(&self.pool, &lease, outcome).await
            }
        }
    }

    fn outcome_for_rpc_error(&self, lease: &crate::jobs::JobLease, error: &RpcError) -> JobOutcome {
        let class = match error {
            RpcError::GenesisMismatch { .. } | RpcError::Observation(_) => FailureClass::Permanent,
            RpcError::Http { status, .. } => reqwest::StatusCode::from_u16(*status)
                .ok()
                .and_then(FailureClass::from_http_status)
                .unwrap_or(FailureClass::Permanent),
            RpcError::Transport { .. }
            | RpcError::ResponseTooLarge { .. }
            | RpcError::Malformed { .. }
            | RpcError::JsonRpc { .. }
            | RpcError::NoEndpoint => FailureClass::Transient,
        };
        self.retry_decision(
            lease,
            AttemptOutcome::Failure {
                class,
                retry_after: None,
            },
            error.to_string(),
        )
    }

    fn outcome_for_app_error(&self, lease: &crate::jobs::JobLease, error: &AppError) -> JobOutcome {
        let class = match error {
            AppError::NotFound(_)
            | AppError::BadRequest(_)
            | AppError::UnprocessableEntity(_)
            | AppError::Config(_)
            | AppError::Forbidden(_)
            | AppError::Unauthorized(_) => FailureClass::Permanent,
            _ => FailureClass::Transient,
        };
        self.retry_decision(
            lease,
            AttemptOutcome::Failure {
                class,
                retry_after: None,
            },
            error.to_string(),
        )
    }

    fn retry_decision(
        &self,
        lease: &crate::jobs::JobLease,
        outcome: AttemptOutcome,
        message: String,
    ) -> JobOutcome {
        let decision = self
            .retry_policy
            .decide(outcome, lease.job.failed_attempts as u32);
        decision_to_job_outcome(decision, message)
    }
}

fn decision_to_job_outcome(decision: RetryDecision, message: String) -> JobOutcome {
    match decision {
        RetryDecision::RetryAfter { delay, .. } => JobOutcome::Retry {
            available_at: Utc::now()
                + chrono::Duration::from_std(delay).expect("retry delay fits chrono"),
            code: "verification_retry".into(),
            message,
        },
        RetryDecision::TerminalFailure => JobOutcome::Failed {
            code: "verification_permanent_failure".into(),
            message,
        },
        RetryDecision::DeadLetter { .. } => JobOutcome::DeadLetter {
            code: "verification_retry_exhausted".into(),
            message,
        },
        RetryDecision::Succeeded | RetryDecision::PollAfter { .. } => JobOutcome::Failed {
            code: "verification_invalid_retry_decision".into(),
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{decision_to_job_outcome, fixed_hash, parse_hash_type};
    use crate::{
        error::AppError,
        verification::retry::{AttemptOutcome, FailureClass, RetryDecision, RetryPolicy},
        verification::{Hash32, HashType},
    };

    #[test]
    fn parses_all_supported_hash_types() {
        assert_eq!(parse_hash_type("data").unwrap(), HashType::Data);
        assert_eq!(parse_hash_type("data1").unwrap(), HashType::Data1);
        assert_eq!(parse_hash_type("data2").unwrap(), HashType::Data2);
        assert_eq!(parse_hash_type("type").unwrap(), HashType::Type);
        assert!(matches!(
            parse_hash_type("unknown"),
            Err(AppError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn accepts_only_fixed_width_hashes() {
        assert_eq!(fixed_hash("digest", vec![7; 32]).unwrap(), Hash32([7; 32]));
        assert!(fixed_hash("digest", vec![7; 31]).is_err());
        assert!(fixed_hash("digest", vec![7; 33]).is_err());
    }

    #[test]
    fn retry_policy_maps_transient_failures_to_backoff_and_exhaustion() {
        let policy = RetryPolicy::new(2, Duration::from_secs(30)).unwrap();
        let first = policy.decide(
            AttemptOutcome::Failure {
                class: FailureClass::Transient,
                retry_after: None,
            },
            0,
        );
        assert!(matches!(
            decision_to_job_outcome(first, "temporary RPC outage".into()),
            crate::jobs::JobOutcome::Retry { .. }
        ));

        let exhausted = policy.decide(
            AttemptOutcome::Failure {
                class: FailureClass::Transient,
                retry_after: None,
            },
            1,
        );
        assert!(matches!(
            exhausted,
            RetryDecision::DeadLetter { failed_attempts: 2 }
        ));
        assert!(matches!(
            decision_to_job_outcome(exhausted, "second outage".into()),
            crate::jobs::JobOutcome::DeadLetter { .. }
        ));
    }

    #[test]
    fn permanent_failure_does_not_enter_retry_wait() {
        let policy = RetryPolicy::new(20, Duration::from_secs(30)).unwrap();
        let decision = policy.decide(
            AttemptOutcome::Failure {
                class: FailureClass::Permanent,
                retry_after: None,
            },
            0,
        );
        assert_eq!(decision, RetryDecision::TerminalFailure);
        assert!(matches!(
            decision_to_job_outcome(decision, "invalid deployment".into()),
            crate::jobs::JobOutcome::Failed { .. }
        ));
    }
}
