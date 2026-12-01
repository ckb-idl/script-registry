//! GitHub OAuth authorization-request state and PKCE support.

use axum_extra::extract::cookie::{Cookie, SameSite};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use redis::{AsyncCommands, aio::ConnectionManager};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::Duration;
use uuid::Uuid;

use crate::{
    config::NodeEnv,
    error::{AppError, HttpResult},
};

const GITHUB_AUTHORIZE_URL: &str = "https://github.com/login/oauth/authorize";
const STATE_TTL_SECONDS: u64 = 600;
const DEFAULT_RETURN_PATH: &str = "/api-docs/";
const OAUTH_NONCE_COOKIE_PREFIX: &str = "registry_oauth_nonce_";

/// State retained server-side until GitHub returns to the callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAuthorization {
    pub state: String,
    pub code_verifier: String,
    pub return_path: String,
    pub browser_nonce: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredAuthorization {
    code_verifier: String,
    return_path: String,
    browser_nonce: String,
}

impl PendingAuthorization {
    pub fn new(return_path: String, browser_nonce: String) -> Self {
        Self {
            state: random_url_safe_token(),
            code_verifier: random_url_safe_token(),
            return_path,
            browser_nonce,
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
        browser_nonce: authorization.browser_nonce.clone(),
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
    browser_nonce: &str,
) -> HttpResult<Option<PendingAuthorization>> {
    let script = redis::Script::new(
        r#"
        local value = redis.call('GET', KEYS[1])
        if not value then
            return nil
        end
        local ok, authorization = pcall(cjson.decode, value)
        if not ok or authorization.browser_nonce ~= ARGV[1] then
            return nil
        end
        redis.call('DEL', KEYS[1])
        return value
        "#,
    );
    let value: Option<String> = script
        .key(state_key(state))
        .arg(browser_nonce)
        .invoke_async(redis)
        .await
        .map_err(AppError::from)?;

    value
        .map(|value| {
            serde_json::from_str::<StoredAuthorization>(&value)
                .map(|stored| PendingAuthorization {
                    state: state.to_string(),
                    code_verifier: stored.code_verifier,
                    return_path: stored.return_path,
                    browser_nonce: stored.browser_nonce,
                })
                .map_err(|error| {
                    AppError::InternalServerError(format!("decode OAuth state: {error}"))
                })
        })
        .transpose()
}

pub fn new_browser_nonce() -> String {
    random_url_safe_token()
}

pub fn browser_nonce_cookie_name(state: &str) -> String {
    format!("{OAUTH_NONCE_COOKIE_PREFIX}{state}")
}

pub fn browser_nonce_cookie(state: &str, nonce: String, node_env: NodeEnv) -> Cookie<'static> {
    Cookie::build((browser_nonce_cookie_name(state), nonce))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(node_env.is_production())
        .path("/auth/github")
        .max_age(Duration::seconds(STATE_TTL_SECONDS as i64))
        .build()
}

pub fn expired_browser_nonce_cookie(state: &str, node_env: NodeEnv) -> Cookie<'static> {
    Cookie::build((browser_nonce_cookie_name(state), ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(node_env.is_production())
        .path("/auth/github")
        .max_age(Duration::ZERO)
        .build()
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

    use super::{
        PendingAuthorization, browser_nonce_cookie, browser_nonce_cookie_name,
        github_authorization_url, validate_return_path,
    };
    use crate::config::NodeEnv;

    #[test]
    fn authorization_uses_pkce_s256_and_preserves_state() {
        let authorization =
            PendingAuthorization::new("/api-docs/".to_string(), "browser-nonce".to_string());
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

    #[test]
    fn browser_nonce_cookie_is_scoped_to_the_oauth_callback_path() {
        let cookie = browser_nonce_cookie("first-state", "nonce".to_string(), NodeEnv::Production);

        assert_eq!(cookie.name(), browser_nonce_cookie_name("first-state"));
        assert_eq!(cookie.path(), Some("/auth/github"));
        assert_eq!(cookie.http_only(), Some(true));
        assert!(cookie.secure().expect("production secure flag"));
    }

    #[test]
    fn concurrent_authorizations_use_distinct_nonce_cookie_names() {
        assert_ne!(
            browser_nonce_cookie_name("first-state"),
            browser_nonce_cookie_name("second-state")
        );
    }
}
