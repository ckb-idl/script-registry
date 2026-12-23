use std::sync::Arc;

use script_registry_server::{
    artifacts::ArtifactService,
    config::Config,
    db::database,
    error::{AppError, HttpResult},
    rpc::CkbRpcClient,
    storage,
    telemetry::init_tracing,
    verification_worker::VerificationWorker,
};

#[tokio::main]
async fn main() -> HttpResult<()> {
    init_tracing()?;
    tracing::info!("Starting worker process...");

    let config = Config::from_env()?;

    let pool = database::build_pool(config.postgres_connection_options()?).await?;
    // The worker may start before the API in a deployment. Migrations use
    // SQLx's database lock, so this is safe when both processes start together.
    database::run_migrations(&pool).await?;
    database::ensure_network(&pool, &config.ckb.testnet).await?;

    let storage = storage::build_storage(&config).await?;

    let rpc = Arc::new(CkbRpcClient::new(&config.ckb.testnet).map_err(|error| {
        AppError::ServiceUnavailable(format!("cannot configure CKB RPC client: {error}"))
    })?);
    let artifacts = Arc::new(ArtifactService::new(
        storage,
        pool.clone(),
        Default::default(),
    ));

    let worker = VerificationWorker::new(
        pool,
        artifacts,
        rpc,
        config.ckb.testnet.clone(),
        config.verification_worker_id,
        std::time::Duration::from_secs(config.verification_lease_secs),
        config.verification_worker_concurrency,
    )?;

    worker.run().await
}
