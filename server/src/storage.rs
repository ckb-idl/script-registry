use std::sync::Arc;

use object_store::{ObjectStore, aws::AmazonS3Builder, local::LocalFileSystem};

use crate::{
    config::Config,
    error::{AppError, HttpResult},
};

pub async fn build_storage(config: &Config) -> HttpResult<Arc<dyn ObjectStore>> {
    match config.storage_provider.as_str() {
        "local" => {
            std::fs::create_dir_all("./local_storage")
                .map_err(|e| AppError::Config(e.to_string()))?;

            let storage = LocalFileSystem::new_with_prefix("./local_storage")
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
                if endpoint.starts_with("http://") {
                    builder = builder.with_allow_http(true);
                }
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
