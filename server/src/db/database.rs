use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::error::{AppError, HttpResult};

pub async fn build_pool(options: PgConnectOptions) -> HttpResult<PgPool> {
    PgPoolOptions::new()
        .min_connections(5)
        .max_connections(20)
        .connect_with(options)
        .await
        .map_err(AppError::from)
}

pub async fn run_migrations(pool: &PgPool) -> HttpResult<()> {
    sqlx::migrate!("src/db/migrations")
        .run(pool)
        .await
        .map_err(AppError::from)
}
