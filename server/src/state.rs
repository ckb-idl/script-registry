use std::sync::Arc;

use object_store::ObjectStore;
use redis::aio::ConnectionManager;
use sqlx::PgPool;

use crate::config::Config;

#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: PgPool,
    pub redis: redis::aio::ConnectionManager,
    pub vellum_claims_enabled: bool,
    pub vellum: crate::vellum::VellumEndpoint,
    pub storage: Arc<dyn ObjectStore>,
    // pub jobs: Arc<JobClient>
}

impl AppState {
    pub fn new(
        config: Config,
        db: PgPool,
        redis: ConnectionManager,
        storage: Arc<dyn ObjectStore>,
        // jobs: Arc<JobClient>
    ) -> Self {
        Self {
            config: Arc::new(config),
            db,
            redis,
            vellum_claims_enabled: false,
            vellum: crate::vellum::VellumEndpoint::Public,
            storage,
        }
    }
}
