//! Exact-byte artifact validation before content-addressed storage.

use std::sync::Arc;

use ckb_idl_cli::{idl::ValidatedIdl, manifest::BindingManifest};
use object_store::ObjectStore;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use thiserror::Error;

use crate::storage::{ArtifactStorageError, artifact_path, get_exact, put_if_absent};

pub const IDL_MEDIA_TYPE: &str = "application/vnd.ckb-idl+json";
pub const BINDING_MANIFEST_MEDIA_TYPE: &str = "application/vnd.ckb-idl-binding-manifest+json";
pub const EXECUTABLE_MEDIA_TYPE: &str = "application/octet-stream";
pub const SOURCE_ARCHIVE_MEDIA_TYPE: &str = "application/zstd";
pub const DOCUMENTATION_MEDIA_TYPE: &str = "text/markdown";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactKind {
    Idl,
    BindingManifest,
    Executable,
    SourceArchive,
    Documentation,
    Other,
}

impl ArtifactKind {
    fn as_db(self) -> &'static str {
        match self {
            Self::Idl => "idl",
            Self::BindingManifest => "binding_manifest",
            Self::Executable => "executable",
            Self::SourceArchive => "source_archive",
            Self::Documentation => "documentation",
            Self::Other => "other",
        }
    }

    fn from_db(value: &str) -> Result<Self, ArtifactError> {
        match value {
            "idl" => Ok(Self::Idl),
            "binding_manifest" => Ok(Self::BindingManifest),
            "executable" => Ok(Self::Executable),
            "source_archive" => Ok(Self::SourceArchive),
            "documentation" => Ok(Self::Documentation),
            "other" => Ok(Self::Other),
            _ => Err(ArtifactError::Database(format!(
                "unknown artifact kind stored in database: {value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Canonicalization {
    None,
    Rfc8785,
}

impl Canonicalization {
    fn as_db(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Rfc8785 => "rfc8785",
        }
    }

    fn from_db(value: &str) -> Result<Self, ArtifactError> {
        match value {
            "none" => Ok(Self::None),
            "rfc8785" => Ok(Self::Rfc8785),
            _ => Err(ArtifactError::Database(format!(
                "unknown artifact canonicalization stored in database: {value}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactLimits {
    pub idl: usize,
    pub binding_manifest: usize,
    pub documentation: usize,
    pub other: usize,
    pub source_archive: usize,
    pub executable: usize,
    pub request: usize,
}

impl Default for ArtifactLimits {
    fn default() -> Self {
        Self {
            idl: 20_480,
            binding_manifest: 65_536,
            documentation: 262_144,
            other: 1_048_576,
            source_archive: 10_485_760,
            executable: 16_777_216,
            request: 20_971_520,
        }
    }
}

impl ArtifactLimits {
    fn limit_for(self, kind: ArtifactKind) -> usize {
        match kind {
            ArtifactKind::Idl => self.idl,
            ArtifactKind::BindingManifest => self.binding_manifest,
            ArtifactKind::Executable => self.executable,
            ArtifactKind::SourceArchive => self.source_archive,
            ArtifactKind::Documentation => self.documentation,
            ArtifactKind::Other => self.other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactInput {
    pub kind: ArtifactKind,
    pub media_type: String,
    pub expected_sha256: Option<[u8; 32]>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedArtifact {
    pub kind: ArtifactKind,
    pub media_type: String,
    pub canonicalization: Canonicalization,
    pub sha256: [u8; 32],
    pub byte_length: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRecord {
    pub sha256: [u8; 32],
    pub byte_length: u64,
    pub media_type: String,
    pub storage_key: String,
    pub kind: ArtifactKind,
    pub canonicalization: Canonicalization,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrievedArtifact {
    pub record: ArtifactRecord,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("artifact is {actual} bytes, exceeding the {limit}-byte {scope} limit")]
    TooLarge {
        scope: &'static str,
        limit: usize,
        actual: usize,
    },
    #[error("media type {actual:?} is not permitted for {kind:?}")]
    InvalidMediaType { kind: ArtifactKind, actual: String },
    #[error("declared SHA-256 does not match exact submitted bytes")]
    DigestMismatch,
    #[error("invalid canonical IDL: {0}")]
    InvalidIdl(String),
    #[error("invalid canonical binding manifest: {0}")]
    InvalidBindingManifest(String),
    #[error("artifact metadata conflicts with the existing digest record {digest}")]
    MetadataConflict { digest: String },
    #[error("stored bytes conflict with the validated artifact digest {digest}")]
    StoredBytesConflict { digest: String },
    #[error("artifact {digest} does not have a database record")]
    NotFound { digest: String },
    #[error("artifact storage is corrupt for {digest}: {reason}")]
    StorageCorruption {
        digest: String,
        reason: &'static str,
    },
    #[error("artifact database operation failed: {0}")]
    Database(String),
    #[error(transparent)]
    Storage(#[from] ArtifactStorageError),
}

pub struct ArtifactService {
    storage: Arc<dyn ObjectStore>,
    database: PgPool,
    limits: ArtifactLimits,
}

impl ArtifactService {
    pub fn new(storage: Arc<dyn ObjectStore>, database: PgPool, limits: ArtifactLimits) -> Self {
        Self {
            storage,
            database,
            limits,
        }
    }

    /// Validates, stores, and records one immutable artifact.
    ///
    /// The object is created before its database row. This ordering prevents a
    /// database reference from pointing to bytes that failed to persist. A
    /// database failure can leave an unreferenced content-addressed object for
    /// later reconciliation, but never a dangling reference.
    pub async fn persist(&self, input: ArtifactInput) -> Result<ArtifactRecord, ArtifactError> {
        let validated = validate(input, self.limits)?;
        let storage_key = artifact_path(&validated.sha256).to_string();

        if let Some(existing) = self.find_by_digest(validated.sha256).await? {
            self.ensure_metadata_matches(&existing, &validated, &storage_key)?;
            self.ensure_stored_bytes(&existing, &validated.bytes)
                .await?;
            return Ok(existing);
        }

        let _ = put_if_absent(
            self.storage.as_ref(),
            &validated.sha256,
            validated.bytes.clone(),
        )
        .await?;
        self.ensure_stored_bytes_at_digest(validated.sha256, &validated.bytes)
            .await?;

        match self.insert_if_absent(&validated, &storage_key).await? {
            Some(record) => Ok(record),
            None => {
                let record = self
                    .find_by_digest(validated.sha256)
                    .await?
                    .ok_or_else(|| {
                        ArtifactError::Database(
                            "artifact disappeared after insert conflict".to_string(),
                        )
                    })?;
                self.ensure_metadata_matches(&record, &validated, &storage_key)?;
                self.ensure_stored_bytes(&record, &validated.bytes).await?;
                Ok(record)
            }
        }
    }

    /// Persists metadata in the caller's transaction so a publication audit
    /// event can commit with the artifact row. Storage remains intentionally
    /// outside the database transaction; a rollback may leave an unreferenced
    /// content-addressed object for reconciliation.
    pub async fn persist_in_transaction(
        &self,
        input: ArtifactInput,
        transaction: &mut Transaction<'_, Postgres>,
    ) -> Result<ArtifactRecord, ArtifactError> {
        let validated = validate(input, self.limits)?;
        let storage_key = artifact_path(&validated.sha256).to_string();
        let row = sqlx::query_as::<_, ArtifactRow>(
            "SELECT sha256, byte_length, media_type, storage_key, kind::text AS kind, canonicalization::text AS canonicalization FROM artifacts WHERE sha256 = $1",
        ).bind(validated.sha256.to_vec()).fetch_optional(&mut **transaction).await.map_err(|e| ArtifactError::Database(e.to_string()))?;
        if let Some(row) = row {
            let record = ArtifactRecord::try_from(row)?;
            self.ensure_metadata_matches(&record, &validated, &storage_key)?;
            self.ensure_stored_bytes(&record, &validated.bytes).await?;
            return Ok(record);
        }
        put_if_absent(
            self.storage.as_ref(),
            &validated.sha256,
            validated.bytes.clone(),
        )
        .await?;
        self.ensure_stored_bytes_at_digest(validated.sha256, &validated.bytes)
            .await?;
        let length = i64::try_from(validated.byte_length).expect("configured limits fit BIGINT");
        let row = sqlx::query_as::<_, ArtifactRow>(
            "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, $2, $3, $4, $5::artifact_kind, $6::artifact_canonicalization) ON CONFLICT (sha256) DO NOTHING RETURNING sha256, byte_length, media_type, storage_key, kind::text AS kind, canonicalization::text AS canonicalization",
        ).bind(validated.sha256.to_vec()).bind(length).bind(&validated.media_type).bind(&storage_key).bind(validated.kind.as_db()).bind(validated.canonicalization.as_db()).fetch_optional(&mut **transaction).await.map_err(|e| ArtifactError::Database(e.to_string()))?;
        let record = match row {
            Some(row) => ArtifactRecord::try_from(row)?,
            None => {
                let row = sqlx::query_as::<_, ArtifactRow>(
                    "SELECT sha256, byte_length, media_type, storage_key, kind::text AS kind, canonicalization::text AS canonicalization FROM artifacts WHERE sha256 = $1",
                ).bind(validated.sha256.to_vec()).fetch_one(&mut **transaction).await.map_err(|e| ArtifactError::Database(e.to_string()))?;
                ArtifactRecord::try_from(row)?
            }
        };
        self.ensure_metadata_matches(&record, &validated, &storage_key)?;
        Ok(record)
    }

    /// Retrieves exact stored bytes only when database metadata and content
    /// address agree. This is an internal service API; public artifact download
    /// routes are added with the public-read API work.
    pub async fn retrieve(&self, sha256: [u8; 32]) -> Result<RetrievedArtifact, ArtifactError> {
        let digest = hex_prefixed(&sha256);
        let record = self
            .find_by_digest(sha256)
            .await?
            .ok_or_else(|| ArtifactError::NotFound {
                digest: digest.clone(),
            })?;
        let expected_key = artifact_path(&sha256).to_string();
        if record.storage_key != expected_key {
            return Err(ArtifactError::StorageCorruption {
                digest,
                reason: "database storage key does not match artifact digest",
            });
        }

        let bytes = match get_exact(self.storage.as_ref(), &sha256, record.byte_length).await {
            Ok(bytes) => bytes,
            Err(ArtifactStorageError::NotFound { .. }) => {
                return Err(ArtifactError::StorageCorruption {
                    digest,
                    reason: "database record exists but object is missing",
                });
            }
            Err(error) => return Err(ArtifactError::Storage(error)),
        };

        if u64::try_from(bytes.len()).expect("usize always fits in u64") != record.byte_length {
            return Err(ArtifactError::StorageCorruption {
                digest,
                reason: "stored byte length does not match database metadata",
            });
        }
        let actual_sha256: [u8; 32] = Sha256::digest(&bytes).into();
        if actual_sha256 != sha256 {
            return Err(ArtifactError::StorageCorruption {
                digest,
                reason: "stored bytes do not match the content-addressed digest",
            });
        }

        Ok(RetrievedArtifact { record, bytes })
    }

    /// Retrieves immutable metadata without reading object bytes.
    pub async fn metadata(
        &self,
        sha256: [u8; 32],
    ) -> Result<Option<ArtifactRecord>, ArtifactError> {
        self.find_by_digest(sha256).await
    }

    async fn find_by_digest(
        &self,
        sha256: [u8; 32],
    ) -> Result<Option<ArtifactRecord>, ArtifactError> {
        let row = sqlx::query_as::<_, ArtifactRow>(
            "SELECT sha256, byte_length, media_type, storage_key, kind::text AS kind, canonicalization::text AS canonicalization FROM artifacts WHERE sha256 = $1",
        )
        .bind(sha256.to_vec())
        .fetch_optional(&self.database)
        .await
        .map_err(|error| ArtifactError::Database(error.to_string()))?;

        row.map(ArtifactRecord::try_from).transpose()
    }

    async fn insert_if_absent(
        &self,
        artifact: &ValidatedArtifact,
        storage_key: &str,
    ) -> Result<Option<ArtifactRecord>, ArtifactError> {
        let byte_length = i64::try_from(artifact.byte_length)
            .expect("configured artifact limits always fit in PostgreSQL BIGINT");
        let row = sqlx::query_as::<_, ArtifactRow>(
            "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, $2, $3, $4, $5::artifact_kind, $6::artifact_canonicalization) ON CONFLICT (sha256) DO NOTHING RETURNING sha256, byte_length, media_type, storage_key, kind::text AS kind, canonicalization::text AS canonicalization",
        )
        .bind(artifact.sha256.to_vec())
        .bind(byte_length)
        .bind(&artifact.media_type)
        .bind(storage_key)
        .bind(artifact.kind.as_db())
        .bind(artifact.canonicalization.as_db())
        .fetch_optional(&self.database)
        .await
        .map_err(|error| ArtifactError::Database(error.to_string()))?;

        row.map(ArtifactRecord::try_from).transpose()
    }

    fn ensure_metadata_matches(
        &self,
        record: &ArtifactRecord,
        artifact: &ValidatedArtifact,
        storage_key: &str,
    ) -> Result<(), ArtifactError> {
        if record.sha256 == artifact.sha256
            && record.byte_length == artifact.byte_length
            && record.media_type == artifact.media_type
            && record.storage_key == storage_key
            && record.kind == artifact.kind
            && record.canonicalization == artifact.canonicalization
        {
            Ok(())
        } else {
            Err(ArtifactError::MetadataConflict {
                digest: hex_prefixed(&artifact.sha256),
            })
        }
    }

    async fn ensure_stored_bytes(
        &self,
        record: &ArtifactRecord,
        expected: &[u8],
    ) -> Result<(), ArtifactError> {
        self.ensure_stored_bytes_at_digest(record.sha256, expected)
            .await
    }

    async fn ensure_stored_bytes_at_digest(
        &self,
        sha256: [u8; 32],
        expected: &[u8],
    ) -> Result<(), ArtifactError> {
        let expected_size = u64::try_from(expected.len()).expect("usize always fits in u64");
        let actual = get_exact(self.storage.as_ref(), &sha256, expected_size).await?;
        if actual == expected {
            Ok(())
        } else {
            Err(ArtifactError::StoredBytesConflict {
                digest: hex_prefixed(&sha256),
            })
        }
    }
}

#[derive(sqlx::FromRow)]
struct ArtifactRow {
    sha256: Vec<u8>,
    byte_length: i64,
    media_type: String,
    storage_key: String,
    kind: String,
    canonicalization: String,
}

impl TryFrom<ArtifactRow> for ArtifactRecord {
    type Error = ArtifactError;

    fn try_from(row: ArtifactRow) -> Result<Self, Self::Error> {
        let sha256: [u8; 32] = row.sha256.try_into().map_err(|_: Vec<u8>| {
            ArtifactError::Database("artifact digest is not 32 bytes".to_string())
        })?;
        let byte_length = u64::try_from(row.byte_length)
            .map_err(|_| ArtifactError::Database("artifact byte length is negative".to_string()))?;

        Ok(Self {
            sha256,
            byte_length,
            media_type: row.media_type,
            storage_key: row.storage_key,
            kind: ArtifactKind::from_db(&row.kind)?,
            canonicalization: Canonicalization::from_db(&row.canonicalization)?,
        })
    }
}

/// Validates artifact policy and exact bytes without changing them.
pub fn validate(
    input: ArtifactInput,
    limits: ArtifactLimits,
) -> Result<ValidatedArtifact, ArtifactError> {
    let actual = input.bytes.len();
    if actual > limits.request {
        return Err(ArtifactError::TooLarge {
            scope: "request",
            limit: limits.request,
            actual,
        });
    }

    let limit = limits.limit_for(input.kind);
    if actual > limit {
        return Err(ArtifactError::TooLarge {
            scope: "artifact",
            limit,
            actual,
        });
    }

    validate_media_type(input.kind, &input.media_type)?;

    let sha256: [u8; 32] = Sha256::digest(&input.bytes).into();
    if input
        .expected_sha256
        .is_some_and(|expected| expected != sha256)
    {
        return Err(ArtifactError::DigestMismatch);
    }

    let canonicalization = match input.kind {
        ArtifactKind::Idl => {
            ValidatedIdl::from_bytes(input.bytes.clone())
                .map_err(|error| ArtifactError::InvalidIdl(error.to_string()))?;
            Canonicalization::Rfc8785
        }
        ArtifactKind::BindingManifest => {
            BindingManifest::from_canonical_bytes(&input.bytes)
                .map_err(|error| ArtifactError::InvalidBindingManifest(error.to_string()))?;
            Canonicalization::Rfc8785
        }
        _ => Canonicalization::None,
    };

    Ok(ValidatedArtifact {
        kind: input.kind,
        media_type: input.media_type,
        canonicalization,
        sha256,
        byte_length: u64::try_from(actual).expect("usize always fits in u64"),
        bytes: input.bytes,
    })
}

fn validate_media_type(kind: ArtifactKind, media_type: &str) -> Result<(), ArtifactError> {
    let expected = match kind {
        ArtifactKind::Idl => IDL_MEDIA_TYPE,
        ArtifactKind::BindingManifest => BINDING_MANIFEST_MEDIA_TYPE,
        ArtifactKind::Executable | ArtifactKind::Other => EXECUTABLE_MEDIA_TYPE,
        ArtifactKind::SourceArchive => SOURCE_ARCHIVE_MEDIA_TYPE,
        ArtifactKind::Documentation => DOCUMENTATION_MEDIA_TYPE,
    };

    if media_type == expected {
        Ok(())
    } else {
        Err(ArtifactError::InvalidMediaType {
            kind,
            actual: media_type.to_owned(),
        })
    }
}

fn hex_prefixed(sha256: &[u8; 32]) -> String {
    format!("0x{}", hex::encode(sha256))
}

#[cfg(test)]
mod tests {
    use ckb_idl_cli::{
        manifest::{BindingManifest, ENCODING, IDL_VERSION, MANIFEST_FORMAT, TrailerManifest},
        trailer::{TRAILER_FLAGS, TRAILER_MAGIC, TRAILER_PAYLOAD_LEN, TRAILER_VERSION},
    };

    use super::{
        ArtifactError, ArtifactInput, ArtifactKind, ArtifactLimits, BINDING_MANIFEST_MEDIA_TYPE,
        Canonicalization, IDL_MEDIA_TYPE, validate,
    };

    const CANONICAL_IDL: &[u8] = br#"{"idl_version":"0.1.0","interfaces":[{"encoding":{"id":"ckb-idl-linear-0.1.0"},"fields":[{"name":"preimage","required":true,"type":"bytes"}],"id":"lock_witness","kind":"witness_args.lock"}]}"#;

    fn input(kind: ArtifactKind, media_type: &str, bytes: Vec<u8>) -> ArtifactInput {
        ArtifactInput {
            kind,
            media_type: media_type.to_owned(),
            expected_sha256: None,
            bytes,
        }
    }

    #[test]
    fn accepts_exact_canonical_idl_without_rewriting_it() {
        let validated = validate(
            input(ArtifactKind::Idl, IDL_MEDIA_TYPE, CANONICAL_IDL.to_vec()),
            ArtifactLimits::default(),
        )
        .expect("canonical IDL validates");

        assert_eq!(validated.bytes, CANONICAL_IDL);
        assert_eq!(validated.canonicalization, Canonicalization::Rfc8785);
    }

    #[test]
    fn rejects_noncanonical_idl_before_storage() {
        let mut noncanonical = CANONICAL_IDL.to_vec();
        noncanonical.push(b'\n');

        assert!(matches!(
            validate(
                input(ArtifactKind::Idl, IDL_MEDIA_TYPE, noncanonical),
                ArtifactLimits::default(),
            ),
            Err(ArtifactError::InvalidIdl(_))
        ));
    }

    #[test]
    fn validates_canonical_binding_manifests() {
        let manifest = BindingManifest {
            format: MANIFEST_FORMAT.to_owned(),
            idl_version: IDL_VERSION.to_owned(),
            encoding: ENCODING.to_owned(),
            executable_file: "contract".to_owned(),
            idl_file: "idl.json".to_owned(),
            idl_sha256: format!("0x{}", "11".repeat(32)),
            clean_executable_ckb_hash: format!("0x{}", "22".repeat(32)),
            bound_code_data_ckb_hash: format!("0x{}", "33".repeat(32)),
            clean_executable_bytes: 1,
            bound_code_data_bytes: 47,
            trailer: TrailerManifest {
                version: TRAILER_VERSION,
                flags: TRAILER_FLAGS,
                payload_length: TRAILER_PAYLOAD_LEN,
                magic_hex: format!("0x{}", hex::encode(TRAILER_MAGIC)),
            },
        };
        let bytes = manifest.to_canonical_bytes().expect("canonical manifest");

        let validated = validate(
            input(
                ArtifactKind::BindingManifest,
                BINDING_MANIFEST_MEDIA_TYPE,
                bytes.clone(),
            ),
            ArtifactLimits::default(),
        )
        .expect("canonical manifest validates");

        assert_eq!(validated.bytes, bytes);
        assert_eq!(validated.canonicalization, Canonicalization::Rfc8785);
    }

    #[test]
    fn rejects_noncanonical_binding_manifests_before_storage() {
        let manifest = BindingManifest {
            format: MANIFEST_FORMAT.to_owned(),
            idl_version: IDL_VERSION.to_owned(),
            encoding: ENCODING.to_owned(),
            executable_file: "contract".to_owned(),
            idl_file: "idl.json".to_owned(),
            idl_sha256: format!("0x{}", "11".repeat(32)),
            clean_executable_ckb_hash: format!("0x{}", "22".repeat(32)),
            bound_code_data_ckb_hash: format!("0x{}", "33".repeat(32)),
            clean_executable_bytes: 1,
            bound_code_data_bytes: 47,
            trailer: TrailerManifest {
                version: TRAILER_VERSION,
                flags: TRAILER_FLAGS,
                payload_length: TRAILER_PAYLOAD_LEN,
                magic_hex: format!("0x{}", hex::encode(TRAILER_MAGIC)),
            },
        };
        let mut bytes = manifest.to_canonical_bytes().expect("canonical manifest");
        bytes.push(b'\n');

        assert!(matches!(
            validate(
                input(
                    ArtifactKind::BindingManifest,
                    BINDING_MANIFEST_MEDIA_TYPE,
                    bytes,
                ),
                ArtifactLimits::default(),
            ),
            Err(ArtifactError::InvalidBindingManifest(_))
        ));
    }

    #[test]
    fn rejects_digest_media_type_and_limit_failures() {
        let expected_sha256 = [0_u8; 32];
        let mut digest_mismatch = input(
            ArtifactKind::Other,
            super::EXECUTABLE_MEDIA_TYPE,
            b"artifact".to_vec(),
        );
        digest_mismatch.expected_sha256 = Some(expected_sha256);
        assert!(matches!(
            validate(digest_mismatch, ArtifactLimits::default()),
            Err(ArtifactError::DigestMismatch)
        ));

        assert!(matches!(
            validate(
                input(
                    ArtifactKind::Idl,
                    "application/json",
                    CANONICAL_IDL.to_vec()
                ),
                ArtifactLimits::default(),
            ),
            Err(ArtifactError::InvalidMediaType { .. })
        ));

        let limits = ArtifactLimits {
            idl: 1,
            ..ArtifactLimits::default()
        };
        assert!(matches!(
            validate(
                input(ArtifactKind::Idl, IDL_MEDIA_TYPE, CANONICAL_IDL.to_vec()),
                limits,
            ),
            Err(ArtifactError::TooLarge {
                scope: "artifact",
                ..
            })
        ));
    }
}
