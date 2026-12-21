//! Durable, single-wallet publication receipts. Only the standalone worker loads a key.
mod chain;

use anyhow::{Result, ensure};
use ckb_jsonrpc_types::Status;
use secp256k1::SecretKey;
use sqlx::{FromRow, PgPool, Postgres, Transaction};
use std::time::Duration;
use uuid::Uuid;
use vellum_sdk::{
    Did,
    ckb_types::{H256, prelude::*},
};

use super::VellumEndpoint;
use chain::Wallet;

#[derive(FromRow)]
#[cfg_attr(test, derive(Default))]
struct Job {
    release_id: Uuid,
    namespace: String,
    package: String,
    version: String,
    published_at: i64,
    subject_did: String,
    provider_subject: String,
    status: String,
    tx_hash: Option<Vec<u8>>,
    signed_tx: Option<Vec<u8>>,
    timed_out: bool,
}

impl Job {
    fn known_unsent(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "prepared")
    }

    fn stop_sending(&self) -> Outcome {
        if self.known_unsent() {
            Outcome::Finished("cancelled")
        } else {
            Outcome::Reconcile
        }
    }

    async fn authorized(&self, db: &mut Transaction<'_, Postgres>, lock: bool) -> Result<bool> {
        let lock = if lock { "FOR SHARE OF i,p" } else { "" };
        let authorized = sqlx::query_scalar::<_, Uuid>(&format!(
            "SELECT i.id FROM vellum_release_claims j JOIN releases r ON r.id = j.release_id
             JOIN publishers p ON p.id = r.published_by_publisher_id
             JOIN publisher_identities i ON i.publisher_id = p.id AND i.id = j.identity_id
             WHERE j.release_id = $1 AND p.status = 'active' AND i.provider = 'github'
               AND i.provider_subject = j.provider_subject AND i.vellum_did = j.subject_did
               AND i.vellum_consent = j.consent AND NOT EXISTS (
                 SELECT 1 FROM publisher_identities other
                 WHERE other.publisher_id = p.id AND other.provider = 'github' AND other.id <> i.id)
             {lock}"
        ))
        .bind(self.release_id)
        .fetch_optional(&mut **db)
        .await?;
        Ok(authorized.is_some())
    }
}

pub struct Issuer {
    wallet: Wallet,
    vellum: VellumEndpoint,
    daily_limit: i64,
}

enum Outcome {
    Prepared(vellum_sdk::Transaction),
    Submitting,
    Submitted,
    Reconcile,
    Finished(&'static str),
}

impl Issuer {
    pub fn new(
        issuer: Did,
        key: SecretKey,
        url: &str,
        vellum: VellumEndpoint,
        daily_limit: i64,
    ) -> Result<Self> {
        ensure!(daily_limit > 0, "invalid daily limit");
        Ok(Self {
            wallet: Wallet::new(issuer, key, url)?,
            vellum,
            daily_limit,
        })
    }

    async fn process(&self, db: &mut Transaction<'_, Postgres>, job: &Job) -> Result<Outcome> {
        let hash = job.tx_hash.as_deref().map(H256::from_slice).transpose()?;
        if let Some(hash) = &hash {
            match self.wallet.status(hash.clone()).await? {
                Status::Committed => return Ok(Outcome::Finished("committed")),
                Status::Rejected => return Ok(Outcome::Finished("failed")),
                Status::Unknown if job.timed_out && job.known_unsent() => {
                    return Ok(Outcome::Finished("failed"));
                }
                _ if job.timed_out || job.status == "reconciling" => return Ok(Outcome::Reconcile),
                Status::Pending | Status::Proposed => return Ok(Outcome::Submitted),
                Status::Unknown => {}
            }
        }

        if !job.authorized(db, false).await?
            || !self
                .vellum
                .profiles(&job.provider_subject)
                .await
                .map_err(|_| anyhow::anyhow!("lookup failed"))?
                .iter()
                .any(|profile| profile.did == job.subject_did)
        {
            return Ok(job.stop_sending());
        }

        match (hash, job.signed_tx.as_deref()) {
            (Some(_), Some(_)) if job.status == "prepared" => Ok(Outcome::Submitting),
            (Some(hash), Some(tx)) => {
                // Serialize the send with unlinking, without locking the account while building the draft.
                if !job.authorized(db, true).await? {
                    return Ok(job.stop_sending());
                }
                self.wallet.submit(job, hash, tx).await?;
                Ok(Outcome::Submitted)
            }
            (None, None) => Ok(Outcome::Prepared(self.wallet.prepare(job).await?)),
            _ => anyhow::bail!("incomplete receipt"),
        }
    }

    pub async fn tick(&self, pool: &PgPool) -> Result<bool> {
        let mut db = pool.begin().await?;
        // Pending inputs must never fund another draft, including across worker restarts.
        if !sqlx::query_scalar::<_, bool>(
            "SELECT pg_try_advisory_xact_lock(hashtext('vellum_release_claims'))",
        )
        .fetch_one(&mut *db)
        .await?
        {
            return Ok(false);
        }
        let job = sqlx::query_as::<_, Job>(
            "SELECT j.release_id, n.normalized_name AS namespace, k.normalized_name AS package,
                    r.normalized_version AS version, floor(extract(epoch FROM r.published_at))::bigint AS published_at,
                    j.subject_did, j.provider_subject, j.status, j.tx_hash, j.signed_tx,
                    coalesce(j.prepared_at < now()-interval '24 hours', false) AS timed_out
             FROM vellum_release_claims j JOIN releases r ON r.id = j.release_id
             JOIN packages k ON k.id = r.package_id JOIN namespaces n ON n.id = k.namespace_id
             WHERE j.retry_at <= now() AND (j.signed_tx IS NOT NULL OR
               (j.status='queued' AND NOT EXISTS
                 (SELECT 1 FROM vellum_release_claims WHERE signed_tx IS NOT NULL)
                 AND (SELECT count(*) FROM vellum_release_claims WHERE prepared_at > now()-interval '24 hours') < $1))
             ORDER BY j.retry_at, j.release_id LIMIT 1 FOR UPDATE OF j"
        )
        .bind(self.daily_limit)
        .fetch_optional(&mut *db)
        .await?;
        let Some(job) = job else {
            return Ok(false);
        };
        let outcome =
            tokio::time::timeout(Duration::from_secs(45), self.process(&mut db, &job)).await;
        match outcome {
            Ok(Ok(Outcome::Prepared(tx))) => {
                // Commit the exact signed bytes before any send, including after a lost RPC response.
                sqlx::query(
                    "UPDATE vellum_release_claims SET status='prepared', signed_tx=$2,
                    tx_hash=$3, prepared_at=now(), attempts=0, retry_at=now() WHERE release_id=$1",
                )
                .bind(job.release_id)
                .bind(tx.as_slice())
                .bind(tx.calc_tx_hash().as_slice())
                .execute(&mut *db)
                .await?;
            }
            Ok(Ok(Outcome::Submitting)) => {
                // Persist intent before the first send. A crash may lose the node's response.
                sqlx::query(
                    "UPDATE vellum_release_claims SET status='submitting', attempts=0, retry_at=now()
                     WHERE release_id=$1",
                )
                .bind(job.release_id)
                .execute(&mut *db)
                .await?;
            }
            Ok(Ok(Outcome::Reconcile)) => {
                sqlx::query(
                    "UPDATE vellum_release_claims SET status='reconciling',
                     retry_at=now()+interval '5 minutes' WHERE release_id=$1",
                )
                .bind(job.release_id)
                .execute(&mut *db)
                .await?;
            }
            Ok(Ok(Outcome::Submitted)) => {
                sqlx::query(
                    "UPDATE vellum_release_claims SET status='submitted', attempts=0,
                     retry_at=now()+interval '30 seconds' WHERE release_id=$1",
                )
                .bind(job.release_id)
                .execute(&mut *db)
                .await?;
            }
            Ok(Ok(Outcome::Finished(status))) => {
                sqlx::query(
                    "UPDATE vellum_release_claims SET status=$2, signed_tx=NULL WHERE release_id=$1",
                )
                .bind(job.release_id)
                .bind(status)
                .execute(&mut *db)
                .await?;
                tracing::info!(release = %job.release_id, status, "publication receipt");
            }
            _ => {
                tracing::warn!(release = %job.release_id, "publication receipt attempt failed");
                sqlx::query(
                    "UPDATE vellum_release_claims SET attempts=least(attempts+1,12),
                     retry_at=now()+interval '15 seconds' * (1 << least(attempts,8)),
                     status=CASE
                         WHEN attempts < 11 THEN status
                         WHEN $2 THEN 'failed'
                         ELSE 'reconciling' END,
                     signed_tx=CASE WHEN attempts>=11 AND $2 THEN NULL ELSE signed_tx END
                     WHERE release_id=$1",
                )
                .bind(job.release_id)
                .bind(job.known_unsent())
                .execute(&mut *db)
                .await?;
            }
        }
        db.commit().await?;
        Ok(true)
    }
}
