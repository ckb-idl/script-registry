//! Authentication and authorization domain types.
//!
//! OAuth transport, session persistence, and HTTP extractors are introduced in
//! later slices. This module defines the provider identity and registry
//! principal contracts those layers share.

use thiserror::Error;
use uuid::Uuid;

pub mod oauth;

/// The only external identity provider supported by M1 authentication.
pub const GITHUB_PROVIDER: &str = "github";

/// Stable GitHub identity and refreshable profile fields obtained after OAuth.
///
/// `provider_subject` is GitHub's durable numeric account ID rendered as text.
/// `login` and `avatar_url` are profile data, never authorization identifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubIdentity {
    pub provider_subject: String,
    pub login: String,
    pub avatar_url: Option<String>,
}

impl GitHubIdentity {
    pub fn new(
        provider_subject: impl Into<String>,
        login: impl Into<String>,
        avatar_url: Option<String>,
    ) -> Result<Self, AuthIdentityError> {
        let provider_subject = provider_subject.into();
        let login = login.into();

        validate_profile_field("GitHub account ID", &provider_subject)?;
        validate_profile_field("GitHub login", &login)?;

        if avatar_url
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(AuthIdentityError::EmptyAvatarUrl);
        }

        Ok(Self {
            provider_subject,
            login,
            avatar_url,
        })
    }
}

/// A registry identity established by a valid session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedPublisher {
    pub publisher_id: Uuid,
    pub github: GitHubIdentity,
}

/// Namespace permissions that future publication handlers must require.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespacePermission {
    Publish,
    ManageMembers,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AuthIdentityError {
    #[error("{field} must contain between 1 and 256 characters")]
    InvalidProfileField { field: &'static str },
    #[error("GitHub avatar URL cannot be empty when present")]
    EmptyAvatarUrl,
}

fn validate_profile_field(field: &'static str, value: &str) -> Result<(), AuthIdentityError> {
    if value.is_empty() || value.chars().count() > 256 {
        return Err(AuthIdentityError::InvalidProfileField { field });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_identity_uses_a_stable_subject_and_profile_fields() {
        let identity = GitHubIdentity::new(
            "123456",
            "octocat",
            Some("https://avatars.githubusercontent.com/u/1".to_string()),
        )
        .expect("valid GitHub identity");

        assert_eq!(identity.provider_subject, "123456");
        assert_eq!(identity.login, "octocat");
    }

    #[test]
    fn github_identity_rejects_invalid_database_bound_values() {
        assert!(GitHubIdentity::new("", "octocat", None).is_err());
        assert!(GitHubIdentity::new("123", "", None).is_err());
        assert!(GitHubIdentity::new("123", "octocat", Some("  ".to_string())).is_err());
    }
}
