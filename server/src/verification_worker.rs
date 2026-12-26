//! Worker-side database loading and verification orchestration helpers.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use ckb_idl_client::{BindingVerificationReport, IdlClient};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{interval, timeout},
};
use uuid::Uuid;

use crate::{
    artifacts::ArtifactService,
    config::CkbNetworkConfig,
    error::{AppError, HttpResult},
    jobs::{
        IdlBindingClaim, JobOutcome, claim_next_for_network, complete,
        complete_with_evidence_and_binding, outcome_for_evidence as base_outcome_for_evidence,
        schedule_stale_revalidations,
    },
    rpc::{CkbRpcClient, DeploymentTarget, RpcError, RpcObservation, observe_deployment_on},
    telemetry::shutdown_signal,
    verification::reorg::{CanonicalLookup, ReorgError},
    verification::retry::{AttemptOutcome, FailureClass, PollReason, RetryDecision, RetryPolicy},
    verification::{BlockObservation, DeploymentEvidence, EvidenceError, Hash32, HashType},
};

const LEASE_COMPLETION_MARGIN: Duration = Duration::from_secs(5);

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

#[derive(Debug, Clone, FromRow)]
struct PreviousClaimRow {
    id: Uuid,
    claim_type: String,
    evidence: Value,
}

#[derive(Debug, Clone, FromRow)]
struct PreviousBindingClaimRow {
    id: Uuid,
    evidence: Value,
}

#[derive(Debug, Clone)]
struct PreviousVerification {
    evidence: DeploymentEvidence,
    claims: Vec<(String, Uuid)>,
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

async fn load_idl_artifact(
    pool: &PgPool,
    deployment_reference_id: Uuid,
) -> HttpResult<Option<(Uuid, Hash32)>> {
    let row = sqlx::query_as::<_, (Uuid, Vec<u8>)>(
        "SELECT attachments.id, artifacts.sha256 \
         FROM deployment_references AS deployments \
         INNER JOIN release_artifacts AS attachments \
             ON attachments.release_id = deployments.release_id \
            AND attachments.role = 'idl' \
         INNER JOIN artifacts \
             ON artifacts.sha256 = attachments.artifact_sha256 \
            AND artifacts.kind = 'idl' \
         WHERE deployments.id = $1",
    )
    .bind(deployment_reference_id)
    .fetch_optional(pool)
    .await
    .map_err(AppError::from)?;
    row.map(|(id, digest)| fixed_hash("IDL artifact SHA-256", digest).map(|digest| (id, digest)))
        .transpose()
}

async fn load_previous_verification(
    pool: &PgPool,
    deployment_reference_id: Uuid,
) -> HttpResult<Option<PreviousVerification>> {
    let rows = sqlx::query_as::<_, PreviousClaimRow>(
        "SELECT id, claim_type::text AS claim_type, evidence
         FROM verification_claims
         WHERE deployment_reference_id = $1
           AND issuer = 'registry'::verification_claim_issuer
           AND claim_type IN ('deployment_inclusion', 'deployment_identity', 'deployment_liveness')
         ORDER BY claim_type, recorded_at DESC, id DESC",
    )
    .bind(deployment_reference_id)
    .fetch_all(pool)
    .await
    .map_err(AppError::from)?;

    let parsed: Vec<(PreviousClaimRow, DeploymentEvidence)> = rows
        .into_iter()
        .map(|row| {
            let evidence: DeploymentEvidence = serde_json::from_value(row.evidence.clone())
                .map_err(|error| {
                    AppError::ServiceUnavailable(format!(
                        "stored verification evidence is invalid: {error}"
                    ))
                })?;
            Ok((row, evidence))
        })
        .collect::<HttpResult<_>>()?;
    let Some((_, evidence)) = parsed.iter().find(|(row, evidence)| {
        row.claim_type == "deployment_inclusion"
            && evidence.observed_block.is_some()
            && (matches!(
                evidence.state,
                crate::verification::ObservationState::Included
                    | crate::verification::ObservationState::Confirmed
                    | crate::verification::ObservationState::Spent
            ) || (matches!(
                evidence.state,
                crate::verification::ObservationState::Reorged
            ) && evidence
                .failure
                .as_ref()
                .is_none_or(|failure| failure.code != "noncanonical_inclusion")))
    }) else {
        return Ok(None);
    };
    let anchor_checked_at = evidence.checked_at_unix_secs;
    let mut claims = parsed
        .iter()
        .filter(|(_, evidence)| evidence.checked_at_unix_secs == anchor_checked_at)
        .map(|(row, _)| (row.claim_type.clone(), row.id))
        .collect::<Vec<_>>();
    let binding_claims = sqlx::query_as::<_, PreviousBindingClaimRow>(
        "SELECT id, evidence
         FROM verification_claims
         WHERE deployment_reference_id = $1
           AND issuer = 'registry'::verification_claim_issuer
           AND claim_type = 'idl_binding'::verification_claim_type
         ORDER BY recorded_at DESC, id DESC",
    )
    .bind(deployment_reference_id)
    .fetch_all(pool)
    .await
    .map_err(AppError::from)?;
    if let Some(binding_claim) = binding_claims.into_iter().find(|binding_claim| {
        binding_claim
            .evidence
            .get("checked_at_unix_secs")
            .and_then(Value::as_u64)
            == Some(anchor_checked_at)
    }) {
        claims.push(("idl_binding".to_string(), binding_claim.id));
    }
    Ok(Some(PreviousVerification {
        evidence: evidence.clone(),
        claims,
    }))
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

fn build_idl_binding_claim(
    interface_artifact_id: Uuid,
    idl_bytes: &[u8],
    executable_bytes: &[u8],
    evidence: &DeploymentEvidence,
) -> Option<IdlBindingClaim> {
    let failure = evidence.failure.as_ref();
    if failure.is_some_and(|failure| failure.code == "executable_mismatch") {
        return Some(IdlBindingClaim {
            interface_artifact_id,
            status: "failed".into(),
            evidence: binding_failure_evidence(
                idl_bytes,
                evidence,
                "executable_mismatch",
                "deployed cell bytes do not match the executable used for binding verification",
                Some(false),
            ),
        });
    }
    if matches!(
        evidence.state,
        crate::verification::ObservationState::Reorged
    ) {
        return Some(IdlBindingClaim {
            interface_artifact_id,
            status: "unavailable".into(),
            evidence: binding_failure_evidence(
                idl_bytes,
                evidence,
                "noncanonical_inclusion",
                "binding evidence is inconclusive because the deployment inclusion is non-canonical",
                None,
            ),
        });
    }
    if !matches!(
        evidence.state,
        crate::verification::ObservationState::Included
            | crate::verification::ObservationState::Confirmed
    ) || evidence.observed_code_hash.is_none()
    {
        // Pending, unavailable, rejected, and spent observations do not have
        // fresh executable bytes with which to establish a new binding claim.
        return None;
    }

    match IdlClient::verify_binding(executable_bytes, idl_bytes) {
        Ok(report) => Some(IdlBindingClaim {
            interface_artifact_id,
            status: "verified".into(),
            evidence: binding_success_evidence(report, evidence),
        }),
        Err(error) => Some(IdlBindingClaim {
            interface_artifact_id,
            status: "failed".into(),
            evidence: binding_failure_evidence(
                idl_bytes,
                evidence,
                error.category(),
                &error.to_string(),
                Some(true),
            ),
        }),
    }
}

fn binding_success_evidence(
    report: BindingVerificationReport,
    deployment: &DeploymentEvidence,
) -> Value {
    serde_json::json!({
        "schema_version": 1,
        "method": "binding_trailer_1",
        "idl_sha256": format!("0x{}", hex::encode(report.idl_sha256)),
        "executable_artifact_sha256": deployment.executable_artifact_sha256,
        "deployed_executable_match": true,
        "trailer_version": report.trailer_version,
        "trailer_flags": report.trailer_flags,
        "clean_executable_bytes": report.clean_executable_bytes,
        "bound_code_data_bytes": report.bound_code_data_bytes,
        "observed_code_hash": deployment.observed_code_hash,
        "observed_block": deployment.observed_block,
        "checked_at_unix_secs": deployment.checked_at_unix_secs,
        "rpc_endpoint_identifier": deployment.rpc_endpoint_identifier,
        "worker_version": deployment.worker_version,
    })
}

fn binding_failure_evidence(
    idl_bytes: &[u8],
    deployment: &DeploymentEvidence,
    code: &str,
    message: &str,
    deployed_executable_match: Option<bool>,
) -> Value {
    let idl_sha256: [u8; 32] = Sha256::digest(idl_bytes).into();
    let mut evidence = serde_json::json!({
        "schema_version": 1,
        "method": "binding_trailer_1",
        "idl_sha256": format!("0x{}", hex::encode(idl_sha256)),
        "executable_artifact_sha256": deployment.executable_artifact_sha256,
        "observed_code_hash": deployment.observed_code_hash,
        "observed_block": deployment.observed_block,
        "checked_at_unix_secs": deployment.checked_at_unix_secs,
        "rpc_endpoint_identifier": deployment.rpc_endpoint_identifier,
        "worker_version": deployment.worker_version,
        "failure": { "code": code, "message": message },
    });
    if let Some(match_state) = deployed_executable_match {
        evidence["deployed_executable_match"] = serde_json::json!(match_state);
    }
    evidence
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
        if lease_duration <= LEASE_COMPLETION_MARGIN || max_concurrency == 0 {
            return Err(AppError::Config(
                "verification worker lease must exceed its five-second completion margin and concurrency must be positive".to_string(),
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

        let (shutdown_sender, mut shutdown_receiver) = watch::channel(false);
        let shutdown_task = tokio::spawn(async move {
            shutdown_signal().await;
            let _ = shutdown_sender.send(true);
        });

        tracing::info!(
            worker_id = %self.worker_id,
            "verification worker started"
        );

        loop {
            tokio::select! {
                changed = shutdown_receiver.changed() => {
                    if changed.is_err() || *shutdown_receiver.borrow() {
                        tracing::info!("verification worker shutting down");
                        self.drain_available_jobs(&mut shutdown_receiver).await?;
                        break;
                    }
                }

                _ = ticker.tick() => {
                    if self.drain_available_jobs(&mut shutdown_receiver).await? {
                        tracing::info!("verification worker shutting down");
                        break;
                    }
                }
            }
        }

        shutdown_task.abort();
        Ok(())
    }

    /// Process currently available jobs once. This is used by integration
    /// tests and is also useful for a supervised one-shot worker invocation.
    pub async fn run_once(&self) -> HttpResult<()> {
        let (_shutdown_sender, mut shutdown_receiver) = watch::channel(false);
        self.drain_available_jobs(&mut shutdown_receiver)
            .await
            .map(|_| ())
    }

    /// Claims stop as soon as shutdown is observed. Already claimed attempts
    /// are allowed to finish, so their leases and evidence complete normally;
    /// an interrupted process remains recoverable through lease expiry.
    async fn drain_available_jobs(&self, shutdown: &mut watch::Receiver<bool>) -> HttpResult<bool> {
        schedule_stale_revalidations(&self.pool, &self.network.slug).await?;
        let mut tasks = JoinSet::new();
        let mut stop_claiming = *shutdown.borrow();
        loop {
            while tasks.len() < self.max_concurrency && !stop_claiming {
                tokio::select! {
                    changed = shutdown.changed() => {
                        stop_claiming = changed.is_err() || *shutdown.borrow();
                    }

                    result = claim_next_for_network(
                        &self.pool,
                        &self.worker_id,
                        self.lease_duration,
                        Some(&self.network.slug),
                    ) => {
                        let Some(lease) = result? else {
                            break;
                        };
                        let worker = self.clone();
                        tasks.spawn(async move { worker.process_claimed(lease).await });
                    }
                }
            }

            if tasks.is_empty() {
                return Ok(stop_claiming);
            }

            let result = tasks
                .join_next()
                .await
                .expect("worker task set is nonempty");
            result.map_err(|error| {
                AppError::ServiceUnavailable(format!("verification task panicked: {error}"))
            })??;
        }
    }

    fn is_stale_lease(error: &AppError) -> bool {
        matches!(
            error,
            AppError::Conflict(message)
                if message == "job lease is stale or no longer owned by this worker"
        )
    }

    async fn process_claimed(&self, lease: crate::jobs::JobLease) -> HttpResult<()> {
        let attempt = timeout(
            self.lease_duration - LEASE_COMPLETION_MARGIN,
            self.process_lease(lease.clone()),
        )
        .await
        .map_err(|_| {
            AppError::ServiceUnavailable(
                "verification attempt exceeded its lease execution budget".to_string(),
            )
        })
        .and_then(|result| result);
        if let Err(error) = attempt {
            if Self::is_stale_lease(&error) {
                tracing::debug!(
                    job_id = %lease.job.id,
                    deployment_id = %lease.job.deployment_reference_id,
                    "discarding result from an expired verification lease"
                );
                return Ok(());
            }
            tracing::error!(
                job_id = %lease.job.id,
                deployment_id = %lease.job.deployment_reference_id,
                error = %error,
                "verification attempt failed"
            );
            let outcome = self.outcome_for_app_error(&lease, &error);
            if let Err(completion_error) = complete(&self.pool, &lease, outcome).await {
                if Self::is_stale_lease(&completion_error) {
                    tracing::debug!(
                        job_id = %lease.job.id,
                        "discarding completion for an expired verification lease"
                    );
                    return Ok(());
                }
                return Err(completion_error);
            }
        }
        Ok(())
    }

    async fn process_lease(&self, lease: crate::jobs::JobLease) -> HttpResult<()> {
        let work = load_verification_work(&self.pool, lease.job.deployment_reference_id).await?;
        let idl_artifact = load_idl_artifact(&self.pool, lease.job.deployment_reference_id).await?;
        let previous =
            load_previous_verification(&self.pool, lease.job.deployment_reference_id).await?;

        let executable = self
            .artifacts
            .retrieve(work.executable_artifact_sha256.0)
            .await
            .map_err(|error| {
                AppError::ServiceUnavailable(format!("executable artifact unavailable: {error}"))
            })?;
        let idl = if let Some((_, digest)) = idl_artifact.as_ref() {
            Some(self.artifacts.retrieve(digest.0).await.map_err(|error| {
                AppError::ServiceUnavailable(format!("IDL artifact unavailable: {error}"))
            })?)
        } else {
            None
        };

        let target = DeploymentTarget {
            network: work.network,
            network_genesis_hash: work.network_genesis_hash,
            transaction_hash: work.transaction_hash,
            output_index: work.output_index,
            hash_type: work.hash_type,
            declared_code_hash: work.declared_code_hash,
            executable_artifact_sha256: work.executable_artifact_sha256,
        };

        let rpc = match self.rpc.select_endpoint().await {
            Ok(rpc) => rpc,
            Err(error) => {
                let outcome = self.outcome_for_rpc_error(&lease, &error);
                complete(&self.pool, &lease, outcome).await?;
                return Ok(());
            }
        };
        match observe_deployment_on(
            &rpc,
            &target,
            &executable.bytes,
            self.network.required_confirmations,
            crate::rpc::unix_now(),
            env!("CARGO_PKG_VERSION"),
        )
        .await
        {
            Ok(evidence) => {
                let (evidence, superseded_claims) = self
                    .apply_reorg_transition(previous, evidence, &rpc)
                    .await?;
                let next_check = Utc::now()
                    + chrono::Duration::from_std(self.network.poll_interval)
                        .expect("poll interval fits chrono");

                let outcome = self.outcome_for_evidence(&lease, &evidence, next_check);
                let binding = idl_artifact.as_ref().and_then(|(artifact_id, _)| {
                    build_idl_binding_claim(
                        *artifact_id,
                        idl.as_ref()
                            .expect("IDL artifact was loaded")
                            .bytes
                            .as_slice(),
                        &executable.bytes,
                        &evidence,
                    )
                });

                if superseded_claims.is_empty() {
                    complete_with_evidence_and_binding(
                        &self.pool,
                        &lease,
                        &evidence,
                        outcome,
                        binding.as_ref(),
                        &[],
                    )
                    .await
                } else {
                    complete_with_evidence_and_binding(
                        &self.pool,
                        &lease,
                        &evidence,
                        outcome,
                        binding.as_ref(),
                        &superseded_claims,
                    )
                    .await
                }
            }

            Err(error) => {
                let outcome = self.outcome_for_rpc_error(&lease, &error);
                complete(&self.pool, &lease, outcome).await
            }
        }
    }

    async fn apply_reorg_transition(
        &self,
        previous: Option<PreviousVerification>,
        current: DeploymentEvidence,
        rpc: &RpcObservation,
    ) -> HttpResult<(DeploymentEvidence, Vec<(String, Uuid)>)> {
        let Some(previous) = previous else {
            return Ok((current, Vec::new()));
        };
        let canonical = match previous.evidence.observed_block.clone() {
            None => CanonicalLookup::Missing,
            Some(block) => match rpc.block_hash(block.number).await {
                Ok(hash) => CanonicalLookup::Found(BlockObservation {
                    number: block.number,
                    hash,
                }),
                Err(_) => CanonicalLookup::Unavailable,
            },
        };
        let transition =
            crate::verification::reorg::transition(&previous.evidence, &current, &canonical)
                .map_err(|error: ReorgError| {
                    AppError::ServiceUnavailable(format!(
                        "reorg transition could not be assessed: {error}"
                    ))
                })?;
        let superseded_claims = if transition.supersede_previous {
            previous.claims
        } else {
            Vec::new()
        };
        Ok((transition.observation, superseded_claims))
    }

    fn outcome_for_evidence(
        &self,
        lease: &crate::jobs::JobLease,
        evidence: &crate::verification::DeploymentEvidence,
        next_check: chrono::DateTime<Utc>,
    ) -> JobOutcome {
        let failure_message = evidence
            .failure
            .as_ref()
            .map(|failure| failure.message.clone())
            .unwrap_or_else(|| "verification observation must be retried".to_string());
        match evidence.state {
            crate::verification::ObservationState::Pending => self.retry_decision(
                lease,
                AttemptOutcome::Poll(PollReason::TransactionPending),
                failure_message,
            ),
            crate::verification::ObservationState::Included => self.retry_decision(
                lease,
                AttemptOutcome::Poll(PollReason::AwaitingConfirmations),
                failure_message,
            ),
            crate::verification::ObservationState::Unavailable
            | crate::verification::ObservationState::Reorged => self.retry_decision(
                lease,
                AttemptOutcome::Failure {
                    class: FailureClass::Transient,
                    retry_after: None,
                },
                failure_message,
            ),
            crate::verification::ObservationState::Confirmed
            | crate::verification::ObservationState::Spent
            | crate::verification::ObservationState::Failed => {
                base_outcome_for_evidence(evidence, next_check)
            }
        }
    }

    fn outcome_for_rpc_error(&self, lease: &crate::jobs::JobLease, error: &RpcError) -> JobOutcome {
        let class = match error {
            // These identify a worker/endpoint configuration problem, not an
            // invalid deployment. Dead-letter them so the existing audited
            // requeue route can resume the job after the endpoint is repaired.
            RpcError::GenesisMismatch { .. } => FailureClass::Configuration,
            RpcError::Observation(error) => match error {
                EvidenceError::BlockAboveTip
                | EvidenceError::InconsistentBlockIdentity
                | EvidenceError::InconsistentConfirmations => FailureClass::Transient,
                EvidenceError::ZeroConfirmations
                | EvidenceError::ConfirmationOverflow
                | EvidenceError::UnsupportedVersion
                | EvidenceError::InvalidTimestamps => FailureClass::Permanent,
            },
            RpcError::Http { status, .. } => {
                if *status == reqwest::StatusCode::UNAUTHORIZED.as_u16() {
                    FailureClass::Configuration
                } else {
                    reqwest::StatusCode::from_u16(*status)
                        .ok()
                        .and_then(FailureClass::from_http_status)
                        .unwrap_or(FailureClass::Permanent)
                }
            }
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

/*
 * The worker implementation above intentionally owns the shutdown policy:
 * shutdown stops new claims, while active leased attempts are allowed to
 * finish and persist their result. Lease expiry remains the recovery path for
 * a process that is forcibly terminated.
 */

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
        RetryDecision::PollAfter { delay, reason } => JobOutcome::Poll {
            available_at: Utc::now()
                + chrono::Duration::from_std(delay).expect("poll delay fits chrono"),
            code: match reason {
                PollReason::TransactionPending => "transaction_pending",
                PollReason::AwaitingConfirmations => "awaiting_confirmations",
                PollReason::Revalidation => "revalidation",
            }
            .into(),
        },
        RetryDecision::Succeeded => JobOutcome::Succeeded,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sha2::Digest;

    use super::{build_idl_binding_claim, decision_to_job_outcome, fixed_hash, parse_hash_type};
    use crate::{
        error::AppError,
        verification::retry::{
            AttemptOutcome, FailureClass, PollReason, RetryDecision, RetryPolicy,
        },
        verification::{
            BlockObservation, DeploymentEvidence, Hash32, HashType, ObservationState,
            VerificationFailure,
        },
    };

    fn canonical_idl() -> Vec<u8> {
        br#"{"idl_version":"0.1.0","interfaces":[{"encoding":{"id":"ckb-idl-linear-0.1.0"},"fields":[],"id":"lock_witness","kind":"witness_args.lock"}]}"#
            .to_vec()
    }

    fn bound_executable(idl: &[u8]) -> Vec<u8> {
        let digest: [u8; 32] = sha2::Sha256::digest(idl).into();
        let mut bytes = b"clean-executable".to_vec();
        bytes.extend_from_slice(&[1, 0]);
        bytes.extend_from_slice(&digest);
        bytes.extend_from_slice(&34_u32.to_le_bytes());
        bytes.extend_from_slice(b"CKBIDL\0\0");
        bytes
    }

    fn evidence(state: ObservationState, failure: Option<&str>) -> DeploymentEvidence {
        DeploymentEvidence {
            schema_version: 1,
            network: "ckb_testnet".into(),
            network_genesis_hash: Hash32([1; 32]),
            transaction_hash: Hash32([2; 32]),
            output_index: 0,
            executable_artifact_sha256: Hash32([9; 32]),
            state,
            observed_block: Some(BlockObservation {
                hash: Hash32([3; 32]),
                number: 10,
            }),
            observed_tip: Some(BlockObservation {
                hash: Hash32([4; 32]),
                number: 11,
            }),
            confirmation_count: 2,
            required_confirmations: std::num::NonZeroU64::new(2).unwrap(),
            observed_code_hash: Some(Hash32([5; 32])),
            observed_hash_type: Some(HashType::Data),
            cell_status: Some(crate::verification::CellStatus::Live),
            spent_by_transaction_hash: None,
            observed_at_unix_secs: 10,
            checked_at_unix_secs: 10,
            rpc_endpoint_identifier: "testnet-rpc".into(),
            worker_version: "test".into(),
            failure: failure.map(|code| VerificationFailure {
                code: code.into(),
                message: "test failure".into(),
            }),
        }
    }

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
    fn records_verified_idl_binding_for_matching_deployed_bytes() {
        let idl = canonical_idl();
        let executable = bound_executable(&idl);
        let claim = build_idl_binding_claim(
            uuid::Uuid::new_v4(),
            &idl,
            &executable,
            &evidence(ObservationState::Confirmed, None),
        )
        .expect("matching executable should produce a binding claim");
        assert_eq!(claim.status, "verified");
        assert_eq!(claim.evidence["method"], "binding_trailer_1");
    }

    #[test]
    fn distinguishes_executable_mismatch_and_reorg_binding_states() {
        let idl = canonical_idl();
        let executable = bound_executable(&idl);
        let mismatch = build_idl_binding_claim(
            uuid::Uuid::new_v4(),
            &idl,
            &executable,
            &evidence(ObservationState::Confirmed, Some("executable_mismatch")),
        )
        .expect("mismatch should produce a failed claim");
        assert_eq!(mismatch.status, "failed");

        let reorg = build_idl_binding_claim(
            uuid::Uuid::new_v4(),
            &idl,
            &executable,
            &evidence(ObservationState::Reorged, Some("noncanonical_inclusion")),
        )
        .expect("reorg should produce an unavailable claim");
        assert_eq!(reorg.status, "unavailable");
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
    fn polling_decisions_remain_queued_without_failure_budget() {
        let policy = RetryPolicy::new(1, Duration::from_secs(30)).unwrap();
        let decision = policy.decide(AttemptOutcome::Poll(PollReason::AwaitingConfirmations), 1);
        assert!(matches!(
            decision_to_job_outcome(decision, "still confirming".into()),
            crate::jobs::JobOutcome::Poll { code, .. } if code == "awaiting_confirmations"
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

    #[test]
    fn configuration_failure_enters_audited_dead_letter_recovery() {
        let policy = RetryPolicy::new(20, Duration::from_secs(30)).unwrap();
        let decision = policy.decide(
            AttemptOutcome::Failure {
                class: FailureClass::Configuration,
                retry_after: None,
            },
            0,
        );
        assert_eq!(decision, RetryDecision::DeadLetter { failed_attempts: 1 });
        assert!(matches!(
            decision_to_job_outcome(decision, "RPC endpoint configuration".into()),
            crate::jobs::JobOutcome::DeadLetter { .. }
        ));
    }
}
