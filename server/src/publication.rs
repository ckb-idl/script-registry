//! Shared validation and audit helpers for M1 publication mutations.

use serde_json::json;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::error::{AppError, HttpResult};

pub fn normalized_version(value: &str) -> HttpResult<String> {
    semver::Version::parse(value)
        .map(|version| version.to_string())
        .map_err(|_| {
            AppError::UnprocessableEntity("version must be valid semantic versioning".to_string())
        })
}

pub fn sha256_bytes(field: &str, value: &str) -> HttpResult<[u8; 32]> {
    let value = value.strip_prefix("0x").ok_or_else(|| {
        AppError::UnprocessableEntity(format!("{field} must be 0x-prefixed SHA-256 hex"))
    })?;
    let bytes = hex::decode(value).map_err(|_| {
        AppError::UnprocessableEntity(format!("{field} must be 0x-prefixed SHA-256 hex"))
    })?;
    bytes
        .try_into()
        .map_err(|_| AppError::UnprocessableEntity(format!("{field} must be exactly 32 bytes")))
}

pub fn normalized_identifier(field: &str, value: &str) -> HttpResult<String> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && value.bytes().enumerate().all(|(index, byte)| match index {
            0 => byte.is_ascii_lowercase(),
            _ => byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_',
        });
    if valid {
        Ok(value.to_string())
    } else {
        Err(AppError::UnprocessableEntity(format!(
            "{field} must match ^[a-z][a-z0-9_]{{0,63}}$"
        )))
    }
}

pub fn required_text(field: &str, value: String, maximum: usize) -> HttpResult<String> {
    if value.trim().is_empty() || value.chars().count() > maximum {
        return Err(AppError::UnprocessableEntity(format!(
            "{field} must contain between 1 and {maximum} characters"
        )));
    }
    Ok(value)
}

pub fn optional_text(
    field: &str,
    value: Option<String>,
    maximum: usize,
) -> HttpResult<Option<String>> {
    if value
        .as_ref()
        .is_some_and(|value| value.chars().count() > maximum)
    {
        return Err(AppError::UnprocessableEntity(format!(
            "{field} must contain at most {maximum} characters"
        )));
    }
    Ok(value)
}

pub async fn record_audit(
    transaction: &mut Transaction<'_, Postgres>,
    actor_publisher_id: Uuid,
    action: &str,
    subject_type: &str,
    subject_ref: String,
    metadata: serde_json::Value,
) -> HttpResult<()> {
    sqlx::query(
        "INSERT INTO audit_events (actor_publisher_id, action, subject_type, subject_ref, metadata) \
         VALUES ($1, $2::audit_action, $3::audit_subject_type, $4, $5)",
    )
    .bind(actor_publisher_id)
    .bind(action)
    .bind(subject_type)
    .bind(subject_ref)
    .bind(metadata)
    .execute(&mut **transaction)
    .await
    .map_err(AppError::from)?;
    Ok(())
}

pub fn audit_metadata(coordinate: &str) -> serde_json::Value {
    json!({ "coordinate": coordinate })
}

#[cfg(test)]
mod tests {
    use super::normalized_identifier;

    #[test]
    fn identifier_validation_requires_the_database_canonical_form() {
        assert_eq!(normalized_identifier("name", "ckb_idl").unwrap(), "ckb_idl");
        assert!(normalized_identifier("name", "CKB").is_err());
        assert!(normalized_identifier("name", "has-hyphen").is_err());
    }

    #[test]
    fn version_and_digest_validation_reject_malformed_values() {
        assert_eq!(super::normalized_version("1.2.3").unwrap(), "1.2.3");
        assert!(super::normalized_version("not-a-version").is_err());
        assert_eq!(
            super::sha256_bytes("digest", &format!("0x{}", "ab".repeat(32))).unwrap(),
            [0xab; 32]
        );
    }
}
