//! GitHub profile exchange and publisher identity persistence.

use reqwest::header::{ACCEPT, USER_AGENT};
use serde::Deserialize;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::{
    auth::{AuthIdentityError, GITHUB_PROVIDER, GitHubIdentity, PublisherAccount, PublisherStatus},
    config::Config,
    error::{AppError, HttpResult},
};

const GITHUB_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER_URL: &str = "https://api.github.com/user";
const GITHUB_USER_AGENT: &str = "ckb-idl-script-registry";
const GITHUB_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Exchanges a GitHub authorization code and resolves the authenticated GitHub
/// account. The OAuth access token is kept only in this method and never
/// persisted, returned, or logged.
#[derive(Clone)]
pub struct GitHubOAuthClient {
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    callback_url: String,
}

impl GitHubOAuthClient {
    pub fn from_config(config: &Config) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(GITHUB_HTTP_TIMEOUT)
                .build()
                .expect("default GitHub HTTP client configuration is valid"),
            client_id: config.github_oauth_client_id.clone(),
            client_secret: config.github_oauth_client_secret.clone(),
            callback_url: config.github_oauth_callback_url.clone(),
        }
    }

    pub async fn resolve_identity(
        &self,
        code: &str,
        code_verifier: &str,
    ) -> HttpResult<GitHubIdentity> {
        let response = self
            .http
            .post(GITHUB_TOKEN_URL)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, GITHUB_USER_AGENT)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code),
                ("redirect_uri", self.callback_url.as_str()),
                ("code_verifier", code_verifier),
            ])
            .send()
            .await
            .map_err(|_| AppError::ServiceUnavailable("GitHub OAuth is unavailable".to_string()))?;
        if !response.status().is_success() {
            return Err(AppError::Unauthorized(
                "GitHub OAuth authorization could not be completed".to_string(),
            ));
        }

        let token = response.json::<GitHubTokenResponse>().await.map_err(|_| {
            AppError::UpstreamInvalidResponse("GitHub OAuth token response".to_string())
        })?;
        let access_token = match token.access_token {
            Some(access_token) => access_token,
            None if token.error.as_deref() == Some("bad_verification_code") => {
                return Err(AppError::Unauthorized(
                    "GitHub OAuth authorization could not be completed".to_string(),
                ));
            }
            None if token.error.is_some() => {
                return Err(AppError::Unauthorized(
                    "GitHub OAuth authorization could not be completed".to_string(),
                ));
            }
            None => {
                return Err(AppError::UpstreamInvalidResponse(
                    "GitHub OAuth token response".to_string(),
                ));
            }
        };

        let response = self
            .http
            .get(GITHUB_USER_URL)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, GITHUB_USER_AGENT)
            .bearer_auth(&access_token)
            .send()
            .await
            .map_err(|_| AppError::ServiceUnavailable("GitHub is unavailable".to_string()))?;
        if !response.status().is_success() {
            return Err(AppError::Unauthorized(
                "GitHub identity could not be verified".to_string(),
            ));
        }

        let user = response
            .json::<GitHubUser>()
            .await
            .map_err(|_| AppError::UpstreamInvalidResponse("GitHub user response".to_string()))?;
        user.into_identity()
            .map_err(|_| AppError::UpstreamInvalidResponse("GitHub user response".to_string()))
    }
}

/// Loads the publisher bound to a stable GitHub account, or creates that
/// binding once. A transaction advisory lock serializes first-login races for
/// the same provider subject.
pub async fn upsert_github_publisher(
    database: &PgPool,
    github: GitHubIdentity,
) -> HttpResult<PublisherAccount> {
    let mut transaction = database.begin().await.map_err(AppError::from)?;
    let identity_lock_key = format!("{GITHUB_PROVIDER}:{}", github.provider_subject);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(identity_lock_key)
        .execute(&mut *transaction)
        .await
        .map_err(AppError::from)?;

    let existing = sqlx::query_as::<_, PublisherRow>(
        "SELECT publishers.id, publishers.status::text AS status FROM publishers \
         INNER JOIN publisher_identities ON publisher_identities.publisher_id = publishers.id \
         WHERE publisher_identities.provider = $1 AND publisher_identities.provider_subject = $2",
    )
    .bind(GITHUB_PROVIDER)
    .bind(&github.provider_subject)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(AppError::from)?;

    let row = match existing {
        Some(row) => {
            sqlx::query(
                "UPDATE publisher_identities SET provider_login = $1, avatar_url = $2 \
                 WHERE provider = $3 AND provider_subject = $4",
            )
            .bind(&github.login)
            .bind(&github.avatar_url)
            .bind(GITHUB_PROVIDER)
            .bind(&github.provider_subject)
            .execute(&mut *transaction)
            .await
            .map_err(AppError::from)?;
            row
        }
        None => {
            let display_name = github.login.chars().take(128).collect::<String>();
            let publisher_id: Uuid = sqlx::query_scalar(
                "INSERT INTO publishers (display_name) VALUES ($1) RETURNING id",
            )
            .bind(display_name)
            .fetch_one(&mut *transaction)
            .await
            .map_err(AppError::from)?;
            sqlx::query(
                "INSERT INTO publisher_identities \
                 (publisher_id, provider, provider_subject, provider_login, avatar_url) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(publisher_id)
            .bind(GITHUB_PROVIDER)
            .bind(&github.provider_subject)
            .bind(&github.login)
            .bind(&github.avatar_url)
            .execute(&mut *transaction)
            .await
            .map_err(AppError::from)?;
            PublisherRow {
                publisher_id,
                status: "active".to_string(),
            }
        }
    };

    transaction.commit().await.map_err(AppError::from)?;
    let status = PublisherStatus::from_db(&row.status).map_err(auth_error)?;
    Ok(PublisherAccount {
        publisher_id: row.publisher_id,
        status,
        github,
    })
}

#[derive(Deserialize)]
struct GitHubTokenResponse {
    access_token: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct GitHubUser {
    id: u64,
    login: String,
    avatar_url: Option<String>,
}

impl GitHubUser {
    fn into_identity(self) -> Result<GitHubIdentity, AuthIdentityError> {
        GitHubIdentity::new(self.id.to_string(), self.login, self.avatar_url)
    }
}

#[derive(sqlx::FromRow)]
struct PublisherRow {
    #[sqlx(rename = "id")]
    publisher_id: Uuid,
    status: String,
}

fn auth_error(error: AuthIdentityError) -> AppError {
    AppError::InternalServerError(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{GitHubTokenResponse, GitHubUser};

    #[test]
    fn github_user_uses_numeric_id_as_provider_subject() {
        let identity = GitHubUser {
            id: 42,
            login: "octocat".to_string(),
            avatar_url: None,
        }
        .into_identity()
        .expect("valid GitHub user");

        assert_eq!(identity.provider_subject, "42");
        assert_eq!(identity.login, "octocat");
    }

    #[test]
    fn oauth_error_payload_is_distinct_from_a_malformed_token_payload() {
        let bad_code: GitHubTokenResponse =
            serde_json::from_str(r#"{"error":"bad_verification_code"}"#)
                .expect("parse OAuth error");
        assert_eq!(bad_code.error.as_deref(), Some("bad_verification_code"));
        assert!(bad_code.access_token.is_none());

        let valid: GitHubTokenResponse =
            serde_json::from_str(r#"{"access_token":"token"}"#).expect("parse OAuth token");
        assert_eq!(valid.access_token.as_deref(), Some("token"));
    }
}
