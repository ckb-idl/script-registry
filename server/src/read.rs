//! Shared public-read API contracts: opaque cursors, page envelopes, and
//! explicit M1 verification-state projections.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{AppError, HttpResult};

pub const DEFAULT_PAGE_LIMIT: u16 = 20;
pub const MAX_PAGE_LIMIT: u16 = 100;
pub const VERIFICATION_FRESHNESS_SECS: u64 = 60 * 60;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct PageQuery {
    /// Maximum number of results. Defaults to 20 and is capped at 100.
    pub limit: Option<u16>,
    /// Opaque cursor returned by a preceding page response.
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    pub limit: u16,
    pub cursor: Option<Cursor>,
}

impl TryFrom<PageQuery> for PageRequest {
    type Error = AppError;

    fn try_from(query: PageQuery) -> HttpResult<Self> {
        let limit = query.limit.unwrap_or(DEFAULT_PAGE_LIMIT);
        if limit == 0 || limit > MAX_PAGE_LIMIT {
            return Err(AppError::BadRequest(format!(
                "limit must be between 1 and {MAX_PAGE_LIMIT}"
            )));
        }
        let cursor = query
            .cursor
            .map(|value| Cursor::decode(&value))
            .transpose()?;
        Ok(Self { limit, cursor })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub sort_key: String,
    pub id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
struct CursorPayload {
    version: u8,
    sort_key: String,
    id: Uuid,
}

impl Cursor {
    pub fn encode(&self) -> String {
        let payload = CursorPayload {
            version: 1,
            sort_key: self.sort_key.clone(),
            id: self.id,
        };
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("cursor serializes"))
    }

    pub fn decode(value: &str) -> HttpResult<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| invalid_cursor())?;
        let payload =
            serde_json::from_slice::<CursorPayload>(&bytes).map_err(|_| invalid_cursor())?;
        if payload.version != 1 || payload.sort_key.is_empty() || payload.sort_key.contains('\0') {
            return Err(invalid_cursor());
        }
        Ok(Self {
            sort_key: payload.sort_key,
            id: payload.id,
        })
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PageMetadata {
    pub limit: u16,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: PageMetadata,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationState {
    Pending,
    Verified,
    PublisherAttested,
    Failed,
    Unavailable,
    NotApplicable,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationFreshness {
    Fresh,
    Stale,
    Unknown,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentRegistrationState {
    None,
    Registered,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DeploymentVerificationResponse {
    pub status: VerificationState,
    pub deployment_inclusion: VerificationState,
    pub deployment_identity: VerificationState,
    pub deployment_liveness: VerificationState,
    pub idl_binding: VerificationState,
    /// Unix seconds from the latest registry observation, if one exists.
    pub observed_at_unix_secs: Option<u64>,
    /// Unix seconds when the latest registry observation was checked.
    pub checked_at_unix_secs: Option<u64>,
    pub freshness: VerificationFreshness,
}

pub fn m1_pending_verification(has_idl: bool) -> DeploymentVerificationResponse {
    DeploymentVerificationResponse {
        status: VerificationState::Pending,
        deployment_inclusion: VerificationState::Pending,
        deployment_identity: VerificationState::Pending,
        deployment_liveness: VerificationState::Pending,
        idl_binding: if has_idl {
            VerificationState::Pending
        } else {
            VerificationState::NotApplicable
        },
        observed_at_unix_secs: None,
        checked_at_unix_secs: None,
        freshness: VerificationFreshness::Unknown,
    }
}

fn invalid_cursor() -> AppError {
    AppError::BadRequest("cursor is invalid or unsupported".to_string())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{
        Cursor, DeploymentRegistrationState, PageQuery, PageRequest, VerificationFreshness,
        VerificationState, m1_pending_verification,
    };

    #[test]
    fn cursor_round_trips_without_exposing_an_offset() {
        let cursor = Cursor {
            sort_key: "release-time".to_string(),
            id: Uuid::new_v4(),
        };
        let decoded = Cursor::decode(&cursor.encode()).expect("decode cursor");
        assert_eq!(decoded, cursor);
    }

    #[test]
    fn page_limits_and_cursor_errors_are_rejected() {
        assert!(
            PageRequest::try_from(PageQuery {
                limit: Some(0),
                cursor: None
            })
            .is_err()
        );
        assert!(
            PageRequest::try_from(PageQuery {
                limit: Some(101),
                cursor: None
            })
            .is_err()
        );
        assert!(
            PageRequest::try_from(PageQuery {
                limit: None,
                cursor: Some("not-a-cursor".to_string())
            })
            .is_err()
        );
    }

    #[test]
    fn cursor_rejects_nul_sort_keys() {
        let cursor = Cursor {
            sort_key: "bad\0key".to_string(),
            id: Uuid::new_v4(),
        };
        assert!(Cursor::decode(&cursor.encode()).is_err());
    }

    #[test]
    fn m1_verification_is_explicitly_pending() {
        assert!(matches!(
            m1_pending_verification(true).idl_binding,
            VerificationState::Pending
        ));
        assert!(matches!(
            m1_pending_verification(false).idl_binding,
            VerificationState::NotApplicable
        ));
        assert!(matches!(
            m1_pending_verification(false).freshness,
            VerificationFreshness::Unknown
        ));
        assert!(matches!(
            DeploymentRegistrationState::None,
            DeploymentRegistrationState::None
        ));
    }
}
