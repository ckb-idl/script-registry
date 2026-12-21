//! M2 observation contracts. These describe RPC observations, not independent
//! proofs of chain consensus. Public reads remain pending until a worker records
//! and projects evidence. Observation states are not the database claim-status enum.

use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::config::CkbNetworkConfig;

pub mod reorg;
pub mod retry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationState {
    Pending,
    Included,
    Confirmed,
    Reorged,
    Spent,
    Failed,
    Unavailable,
}

/// Independent from confirmations: even a deeply confirmed output can be spent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellStatus {
    Live,
    Dead,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HashType {
    Data,
    Data1,
    Data2,
    Type,
}

/// Fixed-width hash serialized as a 0x-prefixed hex string, not a JSON byte array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hash32(#[serde(with = "hash_hex")] pub [u8; 32]);

mod hash_hex {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("0x{}", hex::encode(value)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
        let value = String::deserialize(deserializer)?;
        let encoded = value
            .strip_prefix("0x")
            .filter(|s| s.len() == 64)
            .ok_or_else(|| D::Error::custom("hash must be 0x followed by 64 hex characters"))?;
        let mut hash = [0; 32];
        hex::decode_to_slice(encoded, &mut hash).map_err(D::Error::custom)?;
        Ok(hash)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockObservation {
    pub hash: Hash32,
    pub number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationFailure {
    /// Stable machine-readable reason. Messages must be sanitized before storage.
    pub code: String,
    pub message: String,
}

/// Versioned payload for verification_claims.evidence. Each record is a snapshot;
/// later observations append new evidence rather than changing old records.
/// `state` describes this observation, not an aggregate endorsement of a script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentEvidence {
    pub schema_version: u16,
    pub network: String,
    pub network_genesis_hash: Hash32,
    pub transaction_hash: Hash32,
    pub output_index: u32,
    /// SHA-256 digest of the immutable executable artifact selected by the
    /// deployment registration. This is intentionally distinct from CKB's
    /// selector/code hash below.
    pub executable_artifact_sha256: Hash32,
    pub state: ObservationState,
    pub observed_block: Option<BlockObservation>,
    pub observed_tip: Option<BlockObservation>,
    pub confirmation_count: u64,
    pub required_confirmations: NonZeroU64,
    pub observed_code_hash: Option<Hash32>,
    /// Resolution mode used to evaluate identity; not inferred from cell bytes.
    pub observed_hash_type: Option<HashType>,
    pub cell_status: Option<CellStatus>,
    /// Optional: ordinary live-cell lookups do not identify a spending transaction.
    pub spent_by_transaction_hash: Option<Hash32>,
    /// UTC Unix seconds, kept explicit to avoid ambiguous timestamp strings.
    pub observed_at_unix_secs: u64,
    pub checked_at_unix_secs: u64,
    /// Nonsecret operator label, e.g. "pudge-primary". Never a credential-bearing URL.
    pub rpc_endpoint_identifier: String,
    pub worker_version: String,
    pub failure: Option<VerificationFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EvidenceError {
    #[error("required confirmations must be greater than zero")]
    ZeroConfirmations,
    #[error("observed inclusion block is above the observed tip")]
    BlockAboveTip,
    #[error("confirmation count exceeds u64")]
    ConfirmationOverflow,
    #[error("unsupported evidence schema version")]
    UnsupportedVersion,
    #[error("evidence has inconsistent confirmation fields")]
    InconsistentConfirmations,
    #[error("observed block and tip have inconsistent hashes and heights")]
    InconsistentBlockIdentity,
    #[error("check completion precedes observation time")]
    InvalidTimestamps,
}

/// A configurable confidence threshold, not a CKB finality guarantee.
#[derive(Debug, Clone, Copy)]
pub struct ConfirmationPolicy {
    required: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmationAssessment {
    pub count: u64,
    pub state: ObservationState,
}

impl ConfirmationPolicy {
    pub fn new(required: u64) -> Result<Self, EvidenceError> {
        Ok(Self {
            required: NonZeroU64::new(required).ok_or(EvidenceError::ZeroConfirmations)?,
        })
    }

    pub fn required(self) -> NonZeroU64 {
        self.required
    }

    /// Caller must establish canonical inclusion and a coherent RPC chain view
    /// before passing a block height. Arithmetic alone cannot establish inclusion.
    pub fn assess(
        self,
        block: Option<u64>,
        tip: u64,
    ) -> Result<ConfirmationAssessment, EvidenceError> {
        let Some(block) = block else {
            return Ok(ConfirmationAssessment {
                count: 0,
                state: ObservationState::Pending,
            });
        };
        let count = tip
            .checked_sub(block)
            .ok_or(EvidenceError::BlockAboveTip)?
            .checked_add(1)
            .ok_or(EvidenceError::ConfirmationOverflow)?;
        Ok(ConfirmationAssessment {
            count,
            state: if count >= self.required.get() {
                ObservationState::Confirmed
            } else {
                ObservationState::Included
            },
        })
    }
}

impl TryFrom<&CkbNetworkConfig> for ConfirmationPolicy {
    type Error = EvidenceError;

    fn try_from(config: &CkbNetworkConfig) -> Result<Self, Self::Error> {
        Self::new(config.required_confirmations)
    }
}

impl DeploymentEvidence {
    /// Validate before storing a payload, and after reading a stored payload.
    /// This checks structure/policy only; it does not establish RPC truth.
    pub fn validate(&self) -> Result<(), EvidenceError> {
        if self.schema_version != 1 {
            return Err(EvidenceError::UnsupportedVersion);
        }
        if self.checked_at_unix_secs < self.observed_at_unix_secs {
            return Err(EvidenceError::InvalidTimestamps);
        }
        let assessment = match (&self.observed_block, &self.observed_tip) {
            (Some(block), Some(tip)) => {
                // Structural consistency only; this does not establish ancestry.
                if (block.number == tip.number) != (block.hash == tip.hash) {
                    return Err(EvidenceError::InconsistentBlockIdentity);
                }
                ConfirmationPolicy {
                    required: self.required_confirmations,
                }
                .assess(Some(block.number), tip.number)?
            }
            (None, _) => ConfirmationAssessment {
                count: 0,
                state: ObservationState::Pending,
            },
            (Some(_), None) => return Err(EvidenceError::InconsistentConfirmations),
        };
        if self.confirmation_count != assessment.count
            || (matches!(
                self.state,
                ObservationState::Pending
                    | ObservationState::Included
                    | ObservationState::Confirmed
            ) && self.state != assessment.state)
        {
            return Err(EvidenceError::InconsistentConfirmations);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_progression_and_threshold() {
        let policy = ConfirmationPolicy::new(24).unwrap();
        for (block, tip, count, state) in [
            (None, 100, 0, ObservationState::Pending),
            (Some(100), 100, 1, ObservationState::Included),
            (Some(100), 122, 23, ObservationState::Included),
            (Some(100), 123, 24, ObservationState::Confirmed),
            (Some(100), 124, 25, ObservationState::Confirmed),
        ] {
            assert_eq!(
                policy.assess(block, tip).unwrap(),
                ConfirmationAssessment { count, state }
            );
        }
        assert_eq!(
            ConfirmationPolicy::new(1)
                .unwrap()
                .assess(Some(0), 0)
                .unwrap()
                .state,
            ObservationState::Confirmed
        );
    }

    #[test]
    fn invalid_heights_and_policy_cannot_confirm() {
        assert!(matches!(
            ConfirmationPolicy::new(0),
            Err(EvidenceError::ZeroConfirmations)
        ));
        let policy = ConfirmationPolicy::new(1).unwrap();
        assert_eq!(
            policy.assess(Some(10), 9),
            Err(EvidenceError::BlockAboveTip)
        );
        assert_eq!(
            policy.assess(Some(0), u64::MAX),
            Err(EvidenceError::ConfirmationOverflow)
        );
        assert_eq!(policy.assess(Some(u64::MAX), u64::MAX).unwrap().count, 1);
    }

    pub(super) fn evidence() -> DeploymentEvidence {
        DeploymentEvidence {
            schema_version: 1,
            network: "ckb_testnet".into(),
            network_genesis_hash: Hash32([1; 32]),
            transaction_hash: Hash32([2; 32]),
            output_index: 0,
            executable_artifact_sha256: Hash32([9; 32]),
            state: ObservationState::Confirmed,
            observed_block: Some(BlockObservation {
                hash: Hash32([3; 32]),
                number: 100,
            }),
            observed_tip: Some(BlockObservation {
                hash: Hash32([4; 32]),
                number: 123,
            }),
            confirmation_count: 24,
            required_confirmations: NonZeroU64::new(24).unwrap(),
            observed_code_hash: None,
            observed_hash_type: None,
            cell_status: Some(CellStatus::Dead),
            spent_by_transaction_hash: None,
            observed_at_unix_secs: 1000,
            checked_at_unix_secs: 1001,
            rpc_endpoint_identifier: "pudge-primary".into(),
            worker_version: "test".into(),
            failure: None,
        }
    }

    #[test]
    fn json_evidence_round_trips_with_independent_liveness() {
        let original = evidence();
        original.validate().unwrap();
        let json = serde_json::to_value(&original).unwrap();
        assert_eq!(json["state"], "confirmed");
        assert_eq!(json["cell_status"], "dead");
        assert_eq!(json["transaction_hash"], format!("0x{}", "02".repeat(32)));
        let decoded: DeploymentEvidence = serde_json::from_value(json).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn pending_and_unavailable_observations_need_no_chain_data() {
        for state in [ObservationState::Pending, ObservationState::Unavailable] {
            let mut observation = evidence();
            observation.state = state;
            observation.observed_block = None;
            observation.observed_tip = None;
            observation.confirmation_count = 0;
            observation.cell_status = None;
            observation.validate().unwrap();
            let json = serde_json::to_value(&observation).unwrap();
            let decoded: DeploymentEvidence = serde_json::from_value(json).unwrap();
            assert_eq!(decoded, observation);
        }
    }

    #[test]
    fn observation_state_names_are_stable() {
        for (state, name) in [
            (ObservationState::Pending, "pending"),
            (ObservationState::Included, "included"),
            (ObservationState::Confirmed, "confirmed"),
            (ObservationState::Reorged, "reorged"),
            (ObservationState::Spent, "spent"),
            (ObservationState::Failed, "failed"),
            (ObservationState::Unavailable, "unavailable"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), name);
            assert_eq!(
                serde_json::from_value::<ObservationState>(name.into()).unwrap(),
                state
            );
        }
        assert!(serde_json::from_value::<ObservationState>("verified".into()).is_err());
    }

    #[test]
    fn block_and_tip_identity_must_be_consistent() {
        for (tip_number, tip_hash, expected) in [
            (100, Hash32([3; 32]), Ok(())),
            (123, Hash32([4; 32]), Ok(())),
            (
                100,
                Hash32([4; 32]),
                Err(EvidenceError::InconsistentBlockIdentity),
            ),
            (
                123,
                Hash32([3; 32]),
                Err(EvidenceError::InconsistentBlockIdentity),
            ),
        ] {
            let mut observation = evidence();
            observation.observed_tip = Some(BlockObservation {
                hash: tip_hash,
                number: tip_number,
            });
            // Keep the other fields valid so only block identity differs.
            let assessment = ConfirmationPolicy::new(24)
                .unwrap()
                .assess(Some(100), tip_number)
                .unwrap();
            observation.confirmation_count = assessment.count;
            observation.state = assessment.state;
            assert_eq!(observation.validate(), expected);
        }
    }

    #[test]
    fn invalid_evidence_is_rejected() {
        let original = evidence();
        let mut invalid = original.clone();
        invalid.confirmation_count = 25;
        assert_eq!(
            invalid.validate(),
            Err(EvidenceError::InconsistentConfirmations)
        );
        invalid = original.clone();
        invalid.observed_block = None;
        assert_eq!(
            invalid.validate(),
            Err(EvidenceError::InconsistentConfirmations)
        );
        invalid = original.clone();
        invalid.observed_tip.as_mut().unwrap().number = 99;
        assert_eq!(invalid.validate(), Err(EvidenceError::BlockAboveTip));
        invalid = original.clone();
        invalid.schema_version = 2;
        assert_eq!(invalid.validate(), Err(EvidenceError::UnsupportedVersion));
        invalid = original.clone();
        invalid.checked_at_unix_secs = 999;
        assert_eq!(invalid.validate(), Err(EvidenceError::InvalidTimestamps));
        for value in [
            "0x1234".to_owned(),
            "zz".repeat(32),
            "0x".to_owned() + &"gg".repeat(32),
        ] {
            let mut json = serde_json::to_value(&original).unwrap();
            json["transaction_hash"] = value.into();
            assert!(serde_json::from_value::<DeploymentEvidence>(json).is_err());
        }
        let mut json = serde_json::to_value(&original).unwrap();
        json["required_confirmations"] = 0.into();
        assert!(serde_json::from_value::<DeploymentEvidence>(json).is_err());
    }
}
