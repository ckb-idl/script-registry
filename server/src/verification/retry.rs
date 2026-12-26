//! Retry decisions for the future verification worker. No sleeps, database
//! writes, or automatic dead-letter replay happen here. Persist the decision,
//! failure reason and attempt count with the job when the queue is implemented.

use std::{num::NonZeroU32, time::Duration};

use serde::{Deserialize, Serialize};

use crate::config::CkbNetworkConfig;

const BASE_DELAY_MS: u64 = 5_000;
const MAX_DELAY_MS: u64 = 300_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    RetryWait,
    Succeeded,
    Failed,
    DeadLetter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// Transport errors, timeouts, rate limiting, server errors, or an
    /// inconclusive/malformed upstream response. These do not prove invalidity.
    Transient,
    /// A deterministic invalid deployment. These failures are terminal and
    /// are not eligible for the audited dead-letter recovery path.
    Permanent,
    /// The worker cannot currently use its configured RPC endpoint (for
    /// example, an authentication failure or a genesis mismatch). These are
    /// dead-lettered immediately so an operator can repair the endpoint and
    /// explicitly requeue the job without repeatedly probing bad config.
    Configuration,
}

impl FailureClass {
    /// Successful HTTP responses still require JSON-RPC and payload validation.
    /// JSON-RPC errors returned with HTTP 200 must be classified by the adapter.
    pub fn from_http_status(status: reqwest::StatusCode) -> Option<Self> {
        if status.is_success() {
            None
        } else if status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status.is_server_error()
        {
            Some(Self::Transient)
        } else {
            Some(Self::Permanent)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollReason {
    TransactionPending,
    AwaitingConfirmations,
    Revalidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    Verified,
    Poll(PollReason),
    Failure {
        class: FailureClass,
        /// Parsed Retry-After minimum, if supplied by the server. The adapter
        /// handles header/date parsing; never retry earlier than this duration.
        retry_after: Option<Duration>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Succeeded,
    PollAfter {
        delay: Duration,
        reason: PollReason,
    },
    RetryAfter {
        delay: Duration,
        failed_attempts: u32,
    },
    TerminalFailure,
    DeadLetter {
        failed_attempts: u32,
    },
}

impl RetryDecision {
    pub fn job_state(self) -> JobState {
        match self {
            Self::Succeeded => JobState::Succeeded,
            Self::PollAfter { .. } => JobState::Queued,
            Self::RetryAfter { .. } => JobState::RetryWait,
            Self::TerminalFailure => JobState::Failed,
            Self::DeadLetter { .. } => JobState::DeadLetter,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RetryPolicyError {
    #[error("maximum failed attempts must be greater than zero")]
    ZeroAttempts,
    #[error("poll interval must be greater than zero")]
    ZeroPollInterval,
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    max_failed_attempts: NonZeroU32,
    poll_interval: Duration,
}

impl TryFrom<&CkbNetworkConfig> for RetryPolicy {
    type Error = RetryPolicyError;

    fn try_from(config: &CkbNetworkConfig) -> Result<Self, Self::Error> {
        Self::new(config.max_retry_attempts, config.poll_interval)
    }
}

impl RetryPolicy {
    pub fn new(
        max_failed_attempts: u32,
        poll_interval: Duration,
    ) -> Result<Self, RetryPolicyError> {
        let max_failed_attempts =
            NonZeroU32::new(max_failed_attempts).ok_or(RetryPolicyError::ZeroAttempts)?;
        if poll_interval.is_zero() {
            return Err(RetryPolicyError::ZeroPollInterval);
        }
        Ok(Self {
            max_failed_attempts,
            poll_interval,
        })
    }

    /// `previous_failures` excludes the current outcome. The configured maximum
    /// counts failed executions, including the initial failure: maximum 20 means
    /// the twentieth transient failure dead-letters, not a twenty-first retry.
    /// Polls leave this counter unchanged; verified success ends the job. Reset
    /// the budget only for a new job or an explicit, audited operator requeue.
    pub fn decide(self, outcome: AttemptOutcome, previous_failures: u32) -> RetryDecision {
        self.decide_with_random(outcome, previous_failures, || {
            // Reuse the existing OS-backed UUID v4 randomness. The first four
            // bytes contain no UUID version/variant bits.
            let bytes = uuid::Uuid::new_v4().into_bytes();
            u32::from_be_bytes(bytes[..4].try_into().expect("four bytes"))
        })
    }

    fn decide_with_random(
        self,
        outcome: AttemptOutcome,
        previous_failures: u32,
        mut random: impl FnMut() -> u32,
    ) -> RetryDecision {
        let retry_after = match outcome {
            AttemptOutcome::Verified => return RetryDecision::Succeeded,
            AttemptOutcome::Poll(reason) => {
                return RetryDecision::PollAfter {
                    delay: self.poll_interval,
                    reason,
                };
            }
            AttemptOutcome::Failure {
                class: FailureClass::Permanent,
                ..
            } => return RetryDecision::TerminalFailure,
            AttemptOutcome::Failure {
                class: FailureClass::Configuration,
                ..
            } => {
                return RetryDecision::DeadLetter {
                    failed_attempts: previous_failures.saturating_add(1),
                };
            }
            AttemptOutcome::Failure {
                class: FailureClass::Transient,
                retry_after,
            } => retry_after,
        };
        let failed_attempts = previous_failures.saturating_add(1);
        if failed_attempts >= self.max_failed_attempts.get() {
            return RetryDecision::DeadLetter { failed_attempts };
        }
        // First failure: [0, 5s], then [0, 10s], ..., capped at [0, 300s].
        let cap = (BASE_DELAY_MS * (1u64 << previous_failures.min(6))).min(MAX_DELAY_MS);
        let width = (cap + 1) as u32;
        // Rejection sampling avoids modulo bias. Randomness is injectable for tests.
        let threshold = width.wrapping_neg() % width;
        let sample = loop {
            let value = random();
            if value >= threshold {
                break value % width;
            }
        };
        let delay =
            Duration::from_millis(u64::from(sample)).max(retry_after.unwrap_or(Duration::ZERO));
        RetryDecision::RetryAfter {
            delay,
            failed_attempts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transient(retry_after: Option<Duration>) -> AttemptOutcome {
        AttemptOutcome::Failure {
            class: FailureClass::Transient,
            retry_after,
        }
    }

    #[test]
    fn http_failures_are_classified_without_retrying_auth_or_request_errors() {
        for code in [408, 429, 500, 502, 503, 504] {
            assert_eq!(
                FailureClass::from_http_status(reqwest::StatusCode::from_u16(code).unwrap()),
                Some(FailureClass::Transient)
            );
        }
        for code in [301, 400, 401, 403, 404, 422] {
            assert_eq!(
                FailureClass::from_http_status(reqwest::StatusCode::from_u16(code).unwrap()),
                Some(FailureClass::Permanent)
            );
        }
        assert_eq!(
            FailureClass::from_http_status(reqwest::StatusCode::OK),
            None
        );
    }

    #[test]
    fn jitter_spans_each_exponential_window_and_caps_without_overflow() {
        let policy = RetryPolicy::new(u32::MAX, Duration::from_secs(30)).unwrap();
        for (previous, cap) in [
            (0, 5000u32),
            (1, 10000),
            (2, 20000),
            (5, 160000),
            (6, 300000),
            (100, 300000),
        ] {
            let width = cap + 1;
            // These samples are above the rejection threshold and yield exact bounds.
            for (sample, expected) in [(width, 0), (width + cap, cap)] {
                assert_eq!(
                    policy.decide_with_random(transient(None), previous, || sample),
                    RetryDecision::RetryAfter {
                        delay: Duration::from_millis(u64::from(expected)),
                        failed_attempts: previous + 1,
                    }
                );
            }
        }
        assert_eq!(
            policy.decide(transient(None), u32::MAX),
            RetryDecision::DeadLetter {
                failed_attempts: u32::MAX
            }
        );
    }

    #[test]
    fn retry_after_is_a_minimum_even_when_larger_than_backoff_cap() {
        let policy = RetryPolicy::new(20, Duration::from_secs(30)).unwrap();
        assert_eq!(
            policy.decide_with_random(transient(Some(Duration::from_secs(600))), 0, || 5001),
            RetryDecision::RetryAfter {
                delay: Duration::from_secs(600),
                failed_attempts: 1
            }
        );
    }

    #[test]
    fn polling_and_success_do_not_consume_failure_budget() {
        let policy = RetryPolicy::new(20, Duration::from_secs(30)).unwrap();
        for reason in [
            PollReason::TransactionPending,
            PollReason::AwaitingConfirmations,
            PollReason::Revalidation,
        ] {
            let decision = policy.decide(AttemptOutcome::Poll(reason), 20);
            assert_eq!(
                decision,
                RetryDecision::PollAfter {
                    delay: Duration::from_secs(30),
                    reason
                }
            );
            assert_eq!(decision.job_state(), JobState::Queued);
        }
        assert_eq!(
            policy.decide(AttemptOutcome::Verified, 20),
            RetryDecision::Succeeded
        );
    }

    #[test]
    fn exhausted_and_permanent_failures_are_not_automatically_requeued() {
        let policy = RetryPolicy::new(2, Duration::from_secs(30)).unwrap();
        assert!(matches!(
            policy.decide(transient(None), 0),
            RetryDecision::RetryAfter {
                failed_attempts: 1,
                ..
            }
        ));
        let decision = policy.decide(transient(None), 1);
        assert_eq!(decision, RetryDecision::DeadLetter { failed_attempts: 2 });
        assert_eq!(decision.job_state(), JobState::DeadLetter);
        let decision = policy.decide(
            AttemptOutcome::Failure {
                class: FailureClass::Permanent,
                retry_after: None,
            },
            0,
        );
        assert_eq!(decision, RetryDecision::TerminalFailure);
        assert_eq!(decision.job_state(), JobState::Failed);
        assert_eq!(
            policy.decide(
                AttemptOutcome::Failure {
                    class: FailureClass::Configuration,
                    retry_after: None,
                },
                0,
            ),
            RetryDecision::DeadLetter { failed_attempts: 1 }
        );
        assert_eq!(
            RetryPolicy::new(1, Duration::from_secs(30))
                .unwrap()
                .decide(transient(None), 0),
            RetryDecision::DeadLetter { failed_attempts: 1 }
        );
    }

    #[test]
    fn invalid_policy_is_rejected() {
        assert!(matches!(
            RetryPolicy::new(0, Duration::from_secs(30)),
            Err(RetryPolicyError::ZeroAttempts)
        ));
        assert!(matches!(
            RetryPolicy::new(1, Duration::ZERO),
            Err(RetryPolicyError::ZeroPollInterval)
        ));
    }
}
