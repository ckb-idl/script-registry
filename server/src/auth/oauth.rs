//! GitHub OAuth authorization-request state and PKCE support.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use redis::{AsyncCommands, aio::ConnectionManager};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{AppError, HttpResult};

const GITHUB_AUTHORIZE_URL: &str = "https://github.com/login/oauth/authorize";
const STATE_TTL_SECONDS: u64 = 600;
const DEFAULT_RETURN_PATH: &str = "/api-docs/";

/// State retained server-side until GitHub returns to the callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAuthorization {
    pub state: String,
    pub code_verifier: String,
    pub return_path: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredAuthorization {
    code_verifier: String,
    return_path: String,
}

impl PendingAuthorization {
    pub fn new(return_path: String) -> Self {
        Self {
            state: random_url_safe_token(),
            code_verifier: random_url_safe_token(),
            return_path,
        }
    }

    pub fn code_challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.code_verifier.as_bytes()))
    }
}

/// Only the fixed registry landing page is currently a valid post-login target.
/// Future UI routes must be added here deliberately rather than passing through
/// arbitrary callback query values.
pub fn validate_return_path(return_to: Option<&str>) -> HttpResult<String> {
    match return_to {
        None => Ok(DEFAULT_RETURN_PATH.to_string()),
        Some("/") | Some("/api-docs/") => Ok(return_to.expect("matched Some").to_string()),
        Some(_) => Err(AppError::BadRequest(
            "return_to must be an approved relative registry path".to_string(),
        )),
    }
}

pub fn github_authorization_url(
    client_id: &str,
    callback_url: &str,
    authorization: &PendingAuthorization,
) -> HttpResult<String> {
    let mut url = reqwest::Url::parse(GITHUB_AUTHORIZE_URL).map_err(|error| {
        AppError::InternalServerError(format!("invalid GitHub authorization URL: {error}"))
    })?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", callback_url)
        .append_pair("state", &authorization.state)
        .append_pair("code_challenge", &authorization.code_challenge())
        .append_pair("code_challenge_method", "S256");

    Ok(url.into())
}

pub async fn store_pending_authorization(
    redis: &mut ConnectionManager,
    authorization: &PendingAuthorization,
) -> HttpResult<()> {
    let key = state_key(&authorization.state);
    let value = serde_json::to_string(&StoredAuthorization {
        code_verifier: authorization.code_verifier.clone(),
        return_path: authorization.return_path.clone(),
    })
    .map_err(|error| AppError::InternalServerError(format!("serialize OAuth state: {error}")))?;

    redis
        .set_ex::<_, _, ()>(key, value, STATE_TTL_SECONDS)
        .await
        .map_err(AppError::from)
}

/// Atomically consumes state so a callback cannot be replayed.
pub async fn take_pending_authorization(
    redis: &mut ConnectionManager,
    state: &str,
) -> HttpResult<Option<PendingAuthorization>> {
    let value: Option<String> = redis
        .get_del(state_key(state))
        .await
        .map_err(AppError::from)?;

    value
        .map(|value| {
            serde_json::from_str::<StoredAuthorization>(&value)
                .map(|stored| PendingAuthorization {
                    state: state.to_string(),
                    code_verifier: stored.code_verifier,
                    return_path: stored.return_path,
                })
                .map_err(|error| {
                    AppError::InternalServerError(format!("decode OAuth state: {error}"))
                })
        })
        .transpose()
}

fn state_key(state: &str) -> String {
    format!("script-registry:oauth:github:state:{state}")
}

fn random_url_safe_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};

    use super::{PendingAuthorization, github_authorization_url, validate_return_path};

    #[test]
    fn authorization_uses_pkce_s256_and_preserves_state() {
        let authorization = PendingAuthorization::new("/api-docs/".to_string());
        let url = github_authorization_url(
            "client-id",
            "http://localhost:3000/auth/github/callback",
            &authorization,
        )
        .expect("build authorization URL");
        let query = reqwest::Url::parse(&url)
            .expect("parse URL")
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();

        assert_eq!(query.get("state"), Some(&authorization.state));
        assert_eq!(
            query.get("code_challenge_method"),
            Some(&"S256".to_string())
        );
        assert_eq!(
            query.get("code_challenge"),
            Some(&URL_SAFE_NO_PAD.encode(Sha256::digest(authorization.code_verifier.as_bytes())))
        );
    }

    #[test]
    fn return_path_is_allowlisted() {
        assert_eq!(
            validate_return_path(None).expect("default path"),
            "/api-docs/"
        );
        assert_eq!(validate_return_path(Some("/")).expect("root path"), "/");
        assert_eq!(
            validate_return_path(Some("/api-docs/")).expect("Swagger path"),
            "/api-docs/"
        );
        assert!(validate_return_path(Some("https://attacker.example")).is_err());
        assert!(validate_return_path(Some("//attacker.example")).is_err());
    }
}
