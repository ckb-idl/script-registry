use std::sync::Arc;

use object_store::{
    GetOptions, ObjectStore, PutMode, PutOptions, aws::AmazonS3Builder, local::LocalFileSystem,
    path::Path,
};
use thiserror::Error;

use crate::{
    config::Config,
    error::{AppError, HttpResult},
};

pub async fn build_storage(config: &Config) -> HttpResult<Arc<dyn ObjectStore>> {
    match config.storage_provider.as_str() {
        "local" => {
            std::fs::create_dir_all(&config.object_store_dir)
                .map_err(|e| AppError::Config(e.to_string()))?;

            let storage = LocalFileSystem::new_with_prefix(&config.object_store_dir)
                .map_err(|e| AppError::Config(e.to_string()))?;

            Ok(Arc::new(storage))
        }
        "s3_compat" => {
            let mut builder = AmazonS3Builder::new().with_bucket_name(&config.storage_bucket);
            builder = builder.with_region(&config.storage_region);

            if let Some(endpoint) = &config.storage_endpoint {
                builder = builder
                    .with_endpoint(endpoint)
                    .with_virtual_hosted_style_request(false);
            }

            if let Some(access_key) = &config.storage_access_key_id {
                builder = builder.with_access_key_id(access_key);
            }

            if let Some(secret_key) = &config.storage_secret_access_key {
                builder = builder.with_secret_access_key(secret_key);
            }

            let storage = builder
                .build()
                .map_err(|e| AppError::Config(e.to_string()))?;

            Ok(Arc::new(storage))
        }

        provider => Err(AppError::Config(format!(
            "Unsupported storage provider: {provider}"
        ))),
    }
}

/// Derives the only permitted object path for a SHA-256 artifact digest.
///
/// This intentionally accepts digest bytes, not a client-controlled filename or
/// path. Artifact validation is responsible for proving that the bytes being
/// stored have this digest before calling the write helper.
pub fn artifact_path(sha256: &[u8; 32]) -> Path {
    let hex = hex::encode(sha256);
    Path::from(format!("sha256/{}/{}/{}", &hex[..2], &hex[2..4], hex))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutIfAbsent {
    Created,
    AlreadyPresent,
}

#[derive(Debug, Error)]
pub enum ArtifactStorageError {
    #[error("artifact {digest} was not found")]
    NotFound { digest: String },
    #[error("artifact {digest} is {actual} bytes, expected {expected}")]
    UnexpectedSize {
        digest: String,
        expected: u64,
        actual: u64,
    },
    #[error("object-store {operation} failed for artifact {digest}: {message}")]
    Backend {
        operation: &'static str,
        digest: String,
        message: String,
    },
}

/// Writes an artifact at its digest-derived path without ever overwriting an
/// existing object. A duplicate result is deliberately idempotent; the caller
/// compares immutable database metadata before treating it as success.
pub async fn put_if_absent(
    store: &dyn ObjectStore,
    sha256: &[u8; 32],
    bytes: Vec<u8>,
) -> Result<PutIfAbsent, ArtifactStorageError> {
    let path = artifact_path(sha256);
    let digest = hex_prefixed(sha256);
    let options = PutOptions {
        mode: PutMode::Create,
        ..Default::default()
    };

    match store.put_opts(&path, bytes.into(), options).await {
        Ok(_) => Ok(PutIfAbsent::Created),
        Err(object_store::Error::AlreadyExists { .. }) => Ok(PutIfAbsent::AlreadyPresent),
        Err(error) => Err(ArtifactStorageError::Backend {
            operation: "create",
            digest,
            message: error.to_string(),
        }),
    }
}

/// Reads an object at a digest-derived path only when its reported size matches
/// the expected size. The bounded range prevents an oversized response from
/// being collected into memory if a backend ignores its reported metadata.
pub async fn get_exact(
    store: &dyn ObjectStore,
    sha256: &[u8; 32],
    expected_size: u64,
) -> Result<Vec<u8>, ArtifactStorageError> {
    let path = artifact_path(sha256);
    let digest = hex_prefixed(sha256);
    let options = if expected_size == 0 {
        GetOptions::new().with_head(true)
    } else {
        let range_end =
            expected_size
                .checked_add(1)
                .ok_or_else(|| ArtifactStorageError::Backend {
                    operation: "validate range",
                    digest: digest.clone(),
                    message: "expected object size exceeds the supported range".to_string(),
                })?;
        GetOptions::new().with_range(Some(0..range_end))
    };

    let result = match store.get_opts(&path, options).await {
        Ok(result) => result,
        Err(object_store::Error::NotFound { .. }) => {
            return Err(ArtifactStorageError::NotFound { digest });
        }
        Err(error) => {
            return Err(ArtifactStorageError::Backend {
                operation: "get",
                digest,
                message: error.to_string(),
            });
        }
    };

    let actual_size = u64::try_from(result.meta.size).expect("object sizes fit in u64");
    if actual_size != expected_size {
        return Err(ArtifactStorageError::UnexpectedSize {
            digest,
            expected: expected_size,
            actual: actual_size,
        });
    }

    if expected_size == 0 {
        return Ok(Vec::new());
    }

    let returned_size = result
        .range
        .end
        .checked_sub(result.range.start)
        .ok_or_else(|| ArtifactStorageError::Backend {
            operation: "validate range",
            digest: hex_prefixed(sha256),
            message: "object store returned an invalid byte range".to_string(),
        })?;
    if returned_size != expected_size {
        return Err(ArtifactStorageError::UnexpectedSize {
            digest: hex_prefixed(sha256),
            expected: expected_size,
            actual: returned_size,
        });
    }

    result
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| ArtifactStorageError::Backend {
            operation: "read",
            digest: hex_prefixed(sha256),
            message: error.to_string(),
        })
}

fn hex_prefixed(sha256: &[u8; 32]) -> String {
    format!("0x{}", hex::encode(sha256))
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use object_store::local::LocalFileSystem;
    use uuid::Uuid;

    use super::{ArtifactStorageError, PutIfAbsent, artifact_path, get_exact, put_if_absent};

    fn local_store() -> (Arc<LocalFileSystem>, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("registry-storage-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create test storage root");
        let store = LocalFileSystem::new_with_prefix(&root).expect("create local store");
        (Arc::new(store), root)
    }

    #[tokio::test]
    async fn digest_path_is_sharded_and_independent_of_client_names() {
        let digest = [0xab; 32];
        assert_eq!(
            artifact_path(&digest).as_ref(),
            "sha256/ab/ab/abababababababababababababababababababababababababababababababab"
        );
    }

    #[tokio::test]
    async fn create_is_idempotent_without_overwriting_existing_bytes() {
        let (store, root) = local_store();
        let digest = [0x42; 32];

        assert_eq!(
            put_if_absent(store.as_ref(), &digest, b"first".to_vec())
                .await
                .expect("first write"),
            PutIfAbsent::Created
        );
        assert_eq!(
            put_if_absent(store.as_ref(), &digest, b"second".to_vec())
                .await
                .expect("duplicate write"),
            PutIfAbsent::AlreadyPresent
        );
        assert_eq!(
            get_exact(store.as_ref(), &digest, 5)
                .await
                .expect("read object"),
            b"first"
        );

        fs::remove_dir_all(root).expect("remove test storage root");
    }

    #[tokio::test]
    async fn missing_digest_is_not_silently_treated_as_empty() {
        let (store, root) = local_store();
        let digest = [0x99; 32];

        assert!(matches!(
            get_exact(store.as_ref(), &digest, 0).await,
            Err(ArtifactStorageError::NotFound { .. })
        ));

        fs::remove_dir_all(root).expect("remove test storage root");
    }

    #[tokio::test]
    async fn present_empty_object_passes_metadata_validation() {
        let (store, root) = local_store();
        let digest = [0x00; 32];
        put_if_absent(store.as_ref(), &digest, Vec::new())
            .await
            .expect("write empty object");

        assert_eq!(
            get_exact(store.as_ref(), &digest, 0)
                .await
                .expect("validate empty object"),
            Vec::<u8>::new()
        );

        fs::remove_dir_all(root).expect("remove test storage root");
    }

    #[tokio::test]
    async fn oversized_object_is_rejected_before_collection() {
        let (store, root) = local_store();
        let digest = [0x77; 32];
        put_if_absent(store.as_ref(), &digest, b"oversized".to_vec())
            .await
            .expect("write object");

        assert!(matches!(
            get_exact(store.as_ref(), &digest, 1).await,
            Err(ArtifactStorageError::UnexpectedSize {
                expected: 1,
                actual: 9,
                ..
            })
        ));

        fs::remove_dir_all(root).expect("remove test storage root");
    }
}
