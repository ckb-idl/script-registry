//! Compare observations against a fresh canonical lookup at the old inclusion
//! height. The RPC adapter must supply one coherent, genesis-checked chain view.
//! A timeout, missing transaction, or spent cell alone is not evidence of a reorg.

use serde::{Deserialize, Serialize};

use super::{BlockObservation, DeploymentEvidence, EvidenceError, ObservationState};

/// Result of get_block_hash(previous inclusion height), paired with that height.
#[derive(Debug, Clone)]
pub enum CanonicalLookup {
    Found(BlockObservation),
    Missing,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReorgDetection {
    NotPreviouslyIncluded,
    Unchanged,
    Inconclusive {
        reason: InconclusiveReason,
    },
    Reorged {
        previous_block: BlockObservation,
        replacement_block: BlockObservation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InconclusiveReason {
    RpcUnavailable,
    CanonicalBlockMissing,
    TipBehindPreviousBlock,
    TransactionNotObserved,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReorgError {
    #[error(transparent)]
    InvalidEvidence(#[from] EvidenceError),
    #[error("observations must refer to the same network and deployment")]
    DifferentDeployment,
    #[error("new observation predates the previous completed check")]
    OutOfOrder,
    #[error("canonical lookup does not describe the previous inclusion height")]
    WrongLookupHeight,
    #[error("RPC observations contradict one another")]
    InconsistentView,
}

/// Pure detection: no mutation, RPC requests, database writes, or job enqueueing.
/// `Reorged` invalidates the old inclusion even if the transaction was re-included.
pub fn detect(
    previous: &DeploymentEvidence,
    current: &DeploymentEvidence,
    canonical: &CanonicalLookup,
) -> Result<ReorgDetection, ReorgError> {
    previous.validate()?;
    current.validate()?;
    if previous.network != current.network
        || previous.network_genesis_hash != current.network_genesis_hash
        || previous.transaction_hash != current.transaction_hash
        || previous.output_index != current.output_index
    {
        return Err(ReorgError::DifferentDeployment);
    }
    if current.observed_at_unix_secs < previous.checked_at_unix_secs {
        return Err(ReorgError::OutOfOrder);
    }
    let Some(old) = &previous.observed_block else {
        return Ok(ReorgDetection::NotPreviouslyIncluded);
    };
    if let Some(new) = &current.observed_block {
        if new.hash == old.hash && new.number != old.number {
            return Err(ReorgError::InconsistentView);
        }
    }
    let inconclusive = |reason| Ok(ReorgDetection::Inconclusive { reason });
    let canonical = match canonical {
        CanonicalLookup::Unavailable => return inconclusive(InconclusiveReason::RpcUnavailable),
        CanonicalLookup::Missing => return inconclusive(InconclusiveReason::CanonicalBlockMissing),
        CanonicalLookup::Found(block) => block,
    };
    if canonical.number != old.number {
        return Err(ReorgError::WrongLookupHeight);
    }
    let Some(tip) = &current.observed_tip else {
        return inconclusive(InconclusiveReason::RpcUnavailable);
    };
    if tip.number < old.number {
        return inconclusive(InconclusiveReason::TipBehindPreviousBlock);
    }
    if (tip.number == canonical.number) != (tip.hash == canonical.hash) {
        return Err(ReorgError::InconsistentView);
    }
    // The RPC observer has already established that the transaction's
    // reported inclusion block is noncanonical. In that specific case, the
    // same-height/different-hash pair is the supported reorg signal rather
    // than a contradictory view.
    if canonical.hash != old.hash
        && current
            .failure
            .as_ref()
            .is_some_and(|failure| failure.code == "noncanonical_inclusion")
        && current.observed_block.as_ref() == Some(old)
    {
        return Ok(ReorgDetection::Reorged {
            previous_block: old.clone(),
            replacement_block: canonical.clone(),
        });
    }
    if let Some(new) = &current.observed_block {
        if (new.number == canonical.number) != (new.hash == canonical.hash) {
            return Err(ReorgError::InconsistentView);
        }
    }
    if canonical.hash != old.hash {
        return Ok(ReorgDetection::Reorged {
            previous_block: old.clone(),
            replacement_block: canonical.clone(),
        });
    }
    match &current.observed_block {
        Some(new) if new == old => Ok(ReorgDetection::Unchanged),
        Some(_) => Err(ReorgError::InconsistentView),
        None => inconclusive(InconclusiveReason::TransactionNotObserved),
    }
}

/// Owned transition for the future worker to persist atomically with scheduling.
/// The previous claim remains immutable. `supersede_previous` is a projection
/// instruction, not an UPDATE of the old verification_claims row.
#[derive(Debug, Clone)]
pub struct ReorgTransition {
    pub detection: ReorgDetection,
    /// The last included block retained as the reorg anchor. This is kept
    /// separate from `observation`: an inconclusive/unavailable fresh check
    /// must not replace the anchor used by the next worker check.
    pub reorg_anchor: Option<BlockObservation>,
    pub observation: DeploymentEvidence,
    pub supersede_previous: bool,
    pub reverify: bool,
}

pub fn transition(
    previous: &DeploymentEvidence,
    current: &DeploymentEvidence,
    canonical: &CanonicalLookup,
) -> Result<ReorgTransition, ReorgError> {
    let detection = detect(previous, current, canonical)?;
    let mut observation = current.clone();
    let supersede_previous = matches!(detection, ReorgDetection::Reorged { .. });
    let reverify = supersede_previous || matches!(detection, ReorgDetection::Inconclusive { .. });
    if supersede_previous {
        observation.state = ObservationState::Reorged;
    } else if matches!(detection, ReorgDetection::Inconclusive { .. }) {
        observation.state = ObservationState::Unavailable;
    }
    observation.validate()?;
    Ok(ReorgTransition {
        detection,
        reorg_anchor: previous.observed_block.clone(),
        observation,
        supersede_previous,
        reverify,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verification::{CellStatus, ConfirmationPolicy, Hash32};

    fn block(number: u64, byte: u8) -> BlockObservation {
        BlockObservation {
            number,
            hash: Hash32([byte; 32]),
        }
    }

    fn observations() -> (DeploymentEvidence, DeploymentEvidence) {
        let previous = crate::verification::tests::evidence();
        let mut current = previous.clone();
        current.observed_at_unix_secs = previous.checked_at_unix_secs + 1;
        current.checked_at_unix_secs = current.observed_at_unix_secs + 1;
        (previous, current)
    }

    fn set_inclusion(current: &mut DeploymentEvidence, inclusion: Option<BlockObservation>) {
        let assessment = ConfirmationPolicy::new(24)
            .unwrap()
            .assess(inclusion.as_ref().map(|b| b.number), 123)
            .unwrap();
        current.observed_block = inclusion;
        current.confirmation_count = assessment.count;
        current.state = assessment.state;
    }

    #[test]
    fn unchanged_inclusion_and_spending_are_not_reorgs() {
        let (mut previous, mut current) = observations();
        previous.cell_status = Some(CellStatus::Live);
        current.cell_status = Some(CellStatus::Dead);
        let result =
            transition(&previous, &current, &CanonicalLookup::Found(block(100, 3))).unwrap();
        assert_eq!(result.detection, ReorgDetection::Unchanged);
        assert!(!result.supersede_previous);
        assert!(!result.reverify);
    }

    #[test]
    fn replacement_detected_with_reinclusion_or_transaction_missing() {
        for inclusion in [None, Some(block(100, 5)), Some(block(110, 6))] {
            let (previous, mut current) = observations();
            let saved = previous.clone();
            set_inclusion(&mut current, inclusion);
            let result =
                transition(&previous, &current, &CanonicalLookup::Found(block(100, 5))).unwrap();
            assert!(matches!(result.detection, ReorgDetection::Reorged { .. }));
            assert_eq!(result.observation.state, ObservationState::Reorged);
            assert!(result.supersede_previous && result.reverify);
            assert_eq!(previous, saved);
            assert_eq!(
                result.observation.confirmation_count,
                current.confirmation_count
            );
        }
    }

    #[test]
    fn observer_noncanonical_inclusion_is_reconciled_as_a_reorg() {
        let (previous, mut current) = observations();
        current.failure = Some(crate::verification::VerificationFailure {
            code: "noncanonical_inclusion".into(),
            message: "reported inclusion block is no longer canonical".into(),
        });
        let result = transition(&previous, &current, &CanonicalLookup::Found(block(100, 5)))
            .expect("observer-proven noncanonical inclusion is a reorg");
        assert!(matches!(result.detection, ReorgDetection::Reorged { .. }));
        assert!(result.supersede_previous);
    }

    #[test]
    fn missing_data_and_timeouts_are_inconclusive() {
        let (previous, mut current) = observations();
        set_inclusion(&mut current, None);
        for lookup in [
            CanonicalLookup::Missing,
            CanonicalLookup::Unavailable,
            CanonicalLookup::Found(block(100, 3)),
        ] {
            let result = transition(&previous, &current, &lookup).unwrap();
            assert!(matches!(
                result.detection,
                ReorgDetection::Inconclusive { .. }
            ));
            assert_eq!(result.observation.state, ObservationState::Unavailable);
            assert_eq!(result.reorg_anchor, previous.observed_block);
            assert!(!result.supersede_previous);
            assert!(result.reverify);
        }
        current.observed_tip = Some(block(99, 8));
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Found(block(100, 5))).unwrap(),
            ReorgDetection::Inconclusive {
                reason: InconclusiveReason::TipBehindPreviousBlock
            }
        );
    }

    #[test]
    fn an_inconclusive_check_keeps_the_anchor_for_a_later_same_height_reorg() {
        let (previous, mut inconclusive) = observations();
        set_inclusion(&mut inconclusive, None);
        let unavailable =
            transition(&previous, &inconclusive, &CanonicalLookup::Unavailable).unwrap();
        assert_eq!(unavailable.reorg_anchor, previous.observed_block);
        assert_eq!(unavailable.observation.observed_block, None);

        let mut later = previous.clone();
        later.observed_at_unix_secs = inconclusive.checked_at_unix_secs + 1;
        later.checked_at_unix_secs = later.observed_at_unix_secs + 1;
        set_inclusion(&mut later, Some(block(100, 5)));
        let reorged =
            transition(&previous, &later, &CanonicalLookup::Found(block(100, 5))).unwrap();
        assert!(matches!(reorged.detection, ReorgDetection::Reorged { .. }));
        assert_eq!(reorged.reorg_anchor, previous.observed_block);
    }

    #[test]
    fn malformed_or_mixed_chain_views_are_rejected() {
        let (previous, mut current) = observations();
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Found(block(101, 5))),
            Err(ReorgError::WrongLookupHeight)
        );
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Found(block(100, 5))),
            Err(ReorgError::InconsistentView)
        );
        set_inclusion(&mut current, Some(block(110, 3)));
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Found(block(100, 5))),
            Err(ReorgError::InconsistentView)
        );
        set_inclusion(&mut current, Some(block(110, 6)));
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Found(block(100, 3))),
            Err(ReorgError::InconsistentView)
        );
    }

    #[test]
    fn only_ordered_observations_of_the_same_deployment_can_be_compared() {
        let (previous, current) = observations();
        let lookup = CanonicalLookup::Found(block(100, 3));
        for field in 0..4 {
            let mut other = current.clone();
            match field {
                0 => other.network = "other".into(),
                1 => other.network_genesis_hash = Hash32([9; 32]),
                2 => other.transaction_hash = Hash32([9; 32]),
                _ => other.output_index = 1,
            }
            assert_eq!(
                detect(&previous, &other, &lookup),
                Err(ReorgError::DifferentDeployment)
            );
        }
        let mut older = current;
        older.observed_at_unix_secs = previous.checked_at_unix_secs - 1;
        assert_eq!(
            detect(&previous, &older, &lookup),
            Err(ReorgError::OutOfOrder)
        );
    }

    #[test]
    fn first_inclusion_is_not_a_reorg() {
        let (mut previous, current) = observations();
        set_inclusion(&mut previous, None);
        assert_eq!(
            detect(&previous, &current, &CanonicalLookup::Unavailable).unwrap(),
            ReorgDetection::NotPreviouslyIncluded
        );
    }
}
