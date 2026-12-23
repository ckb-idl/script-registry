use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::{
    config::CkbNetworkConfig,
    error::{AppError, HttpResult},
};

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

pub async fn ensure_network(pool: &PgPool, network: &CkbNetworkConfig) -> HttpResult<()> {
    let expected_genesis = network.genesis_hash.to_vec();

    sqlx::query(
        r#"
        INSERT INTO networks (slug, display_name, genesis_hash)
        VALUES ($1, $2, $3)
        ON CONFLICT (slug) DO NOTHING
        "#,
    )
    .bind(&network.slug)
    .bind(&network.display_name)
    .bind(&expected_genesis)
    .execute(pool)
    .await
    .map_err(AppError::from)?;

    let stored_genesis: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT genesis_hash FROM networks WHERE slug = $1")
            .bind(&network.slug)
            .fetch_optional(pool)
            .await
            .map_err(AppError::from)?;

    let Some(stored_genesis) = stored_genesis else {
        return Err(AppError::Config(format!(
            "network '{}' could not be created or loaded",
            network.slug
        )));
    };

    if stored_genesis != expected_genesis {
        return Err(AppError::Config(format!(
            "network '{}' has a different genesis hash that configuration",
            network.slug
        )));
    }

    Ok(())
}
