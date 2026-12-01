//! Exact-byte artifact validation before content-addressed storage.

use ckb_idl_cli::{idl::ValidatedIdl, manifest::BindingManifest};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::storage::ArtifactStorageError;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Canonicalization {
    None,
    Rfc8785,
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
    #[error(transparent)]
    Storage(#[from] ArtifactStorageError),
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
