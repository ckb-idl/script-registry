use anyhow::{Result, ensure};
use ckb_hash::blake2b_256;
use ckb_jsonrpc_types::{Either, Status};
use ckb_sdk::{
    CkbRpcAsyncClient, ScriptGroup,
    traits::SecpCkbRawKeySigner,
    unlock::{ScriptSigner, SecpSighashScriptSigner},
};
use secp256k1::{Secp256k1, SecretKey};
use serde_json::json;
use time::OffsetDateTime;
use vellum_sdk::{
    Chain, Claim, Did, RpcClient, ScriptConfig, SignerConfig, Subject, Transaction,
    WriteClaimInput, WriteOptions,
    ckb_types::{H256, h256, prelude::*},
    write_claim,
};

use super::Job;

const SCHEMA: H256 = h256!("0xe6e38631218d79e597682399125f7205bdb5957ce7af211afd8c53884eac8789");

pub(super) struct Wallet {
    issuer: Did,
    signer: SignerConfig,
    key: SecpSighashScriptSigner,
    chain: RpcClient,
    node: CkbRpcAsyncClient,
}

fn release_claim(job: &Job, issuer: Did, issued_at: u64) -> Result<WriteClaimInput> {
    ensure!(
        job.published_at > 0 && job.published_at as u64 <= issued_at,
        "invalid release time"
    );
    ensure!(
        job.release_id.get_version_num() == 4
            && job.release_id.get_variant() == uuid::Variant::RFC4122,
        "invalid release ID"
    );
    ensure!(
        semver::Version::parse(&job.version)?.to_string() == job.version,
        "invalid version"
    );
    let nonce = blake2b_256(format!("ckb-idl.release-published.v1:{}", job.release_id));
    let payload = serde_json::from_value(json!({
        "release_id":job.release_id,
        "namespace":job.namespace,
        "package":job.package,
        "version":job.version,
        "published_at":job.published_at,
    }))?;
    Ok(WriteClaimInput {
        subject: Subject::Did(job.subject_did.parse()?),
        schema_hash: SCHEMA.0,
        claim: Claim {
            issuer,
            nonce,
            issued_at,
            expires_at: None,
            payload,
        },
        capacity: None,
    })
}

impl Wallet {
    pub(super) fn new(issuer: Did, key: SecretKey, url: &str) -> Result<Self> {
        let hash = blake2b_256(key.public_key(&Secp256k1::new()).serialize());
        let chain = RpcClient::new(url, "ckt")?;
        Ok(Self {
            issuer,
            signer: SignerConfig::testnet_secp256k1(hash[..20].try_into()?),
            key: SecpSighashScriptSigner::new(Box::new(SecpCkbRawKeySigner::new_with_secret_keys(
                vec![key],
            ))),
            chain,
            node: CkbRpcAsyncClient::with_builder(url, |http| {
                http.redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(10))
            })
            .map_err(|_| anyhow::anyhow!("invalid CKB client"))?,
        })
    }

    pub(super) async fn prepare(&self, job: &Job) -> Result<Transaction> {
        let input = release_claim(
            job,
            self.issuer,
            OffsetDateTime::now_utc().unix_timestamp().try_into()?,
        )?;
        let draft = write_claim(
            &self.chain,
            &ScriptConfig::testnet(),
            &input,
            WriteOptions::new(&self.signer),
        )
        .await?;
        // No base transaction or separate payer. The SDK funds every input from this lock.
        let tx = draft.tx.into_view();
        let mut group = ScriptGroup::from_lock_script(&self.signer.locks[0]);
        group.input_indices = (0..tx.inputs().len()).collect();
        ensure!(!group.input_indices.is_empty(), "missing payer input");
        Ok(self.key.sign_tx(&tx, &group)?.data())
    }

    pub(super) async fn status(&self, hash: H256) -> Result<Status> {
        ensure!(
            self.chain.network().await? == ScriptConfig::testnet().network,
            "wrong network"
        );
        let Some(result) = self.node.get_transaction(hash.clone()).await? else {
            return Ok(Status::Unknown);
        };
        if result.tx_status.status == Status::Committed {
            let Some(Either::Left(tx)) = result.transaction.map(|tx| tx.inner) else {
                anyhow::bail!("committed transaction missing");
            };
            ensure!(
                tx.hash == hash
                    && Transaction::from(tx.inner).calc_tx_hash().as_slice() == hash.as_bytes(),
                "transaction mismatch"
            );
        }
        Ok(result.tx_status.status)
    }

    pub(super) async fn submit(&self, job: &Job, hash: H256, bytes: &[u8]) -> Result<()> {
        let tx = Transaction::from_slice(bytes)?;
        ensure!(
            tx.calc_tx_hash().as_slice() == hash.as_bytes(),
            "transaction mismatch"
        );
        let config = ScriptConfig::testnet();
        let output = tx
            .raw()
            .outputs()
            .get(0)
            .ok_or_else(|| anyhow::anyhow!("missing claim"))?;
        let data = tx
            .raw()
            .outputs_data()
            .get(0)
            .ok_or_else(|| anyhow::anyhow!("missing claim data"))?;
        let receipt = config
            .scripts
            .decode_claim_cell(&output, &data.raw_data())?;
        let expected = release_claim(job, self.issuer, receipt.claim.issued_at)?;
        ensure!(
            receipt.schema_hash == expected.schema_hash
                && receipt.claim == expected.claim
                && output.lock() == config.subject_lock(&expected.subject)?,
            "stored receipt mismatch"
        );
        ensure!(
            self.node.send_transaction(tx.into(), None).await? == hash,
            "unexpected transaction hash"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_vellum_typescript_receipt() {
        let job = Job {
            release_id: "070b0282-3e4a-470e-815c-4cf1aa4c7772".parse().unwrap(),
            namespace: "acme".into(),
            package: "timelock".into(),
            version: "1.2.3-rc.1+build.7".into(),
            published_at: 1798000000,
            subject_did: Did([22; 20]).to_string(),
            ..Default::default()
        };
        let claim = release_claim(&job, Did([0x11; 20]), 1798000010).unwrap();
        assert_eq!(
            hex::encode(blake2b_256(claim.claim.encode().unwrap())),
            "9ed4f26decf053b3f45148312948936e40b03c07c4f4f6d258d4726e357e4e3c"
        );
        assert!(release_claim(&job, Did([0x11; 20]), 1797999999).is_err());
    }
}
