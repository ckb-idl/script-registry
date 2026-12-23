use script_registry_server::{
    app::build_app,
    cache,
    config::Config,
    db::database,
    error::HttpResult,
    state::AppState,
    storage,
    telemetry::{init_tracing, shutdown_signal},
};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> HttpResult<()> {
    dotenvy::dotenv().ok();
    init_tracing()?;
    let config = Config::from_env()?;

    let postgres_options = config.postgres_connection_options()?;
    let pool = database::build_pool(postgres_options).await?;
    database::run_migrations(&pool).await?;
    database::ensure_network(&pool, &config.ckb.testnet).await?;

    let redis_info = config.redis_connection_info()?;
    let mut redis = cache::build_redis(redis_info).await?;
    cache::ping(&mut redis).await?;

    let storage = storage::build_storage(&config).await?;
    // let jobs

    let port = config.port;
    let mut state = AppState::new(config, pool.clone(), redis, storage);
    state.vellum_claims_enabled = std::env::var("VELLUM_RELEASE_CLAIMS").as_deref() == Ok("true");
    let app = build_app(state)?;

    let listener = TcpListener::bind(("0.0.0.0", port)).await?;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    pool.close().await;

    Ok(())
}
