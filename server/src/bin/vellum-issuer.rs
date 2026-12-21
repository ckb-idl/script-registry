use anyhow::{Result, ensure};
use script_registry_server::{
    telemetry,
    vellum::{VellumEndpoint, issuer::Issuer},
};
use secp256k1::SecretKey;
use sqlx::postgres::PgPoolOptions;
use std::{env, fs, time::Duration};
use zeroize::Zeroizing;

fn load_key() -> Result<SecretKey> {
    let file = fs::File::open(env::var("VELLUM_ISSUER_KEY_FILE")?)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 128,
        "invalid key file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "issuer key file must be private"
        );
    }
    let text = Zeroizing::new(std::io::read_to_string(file)?);
    let mut bytes = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(text.trim(), bytes.as_mut())
        .map_err(|_| anyhow::anyhow!("invalid key file"))?;
    Ok(SecretKey::from_byte_array(&bytes)?)
}

#[tokio::main]
async fn main() -> Result<()> {
    telemetry::init_tracing()?;
    ensure!(
        env::var("VELLUM_RELEASE_CLAIMS").as_deref() == Ok("true"),
        "publication claims disabled"
    );
    let issuer = Issuer::new(
        env::var("VELLUM_ISSUER_DID")?.parse()?,
        load_key()?,
        &env::var("VELLUM_CKB_RPC_URL")?,
        VellumEndpoint::Public,
        env::var("VELLUM_DAILY_CLAIM_LIMIT")?.parse()?,
    )?;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&env::var("VELLUM_DATABASE_URL")?)
        .await
        .map_err(|_| anyhow::anyhow!("issuer database unavailable"))?;
    let worker = async {
        loop {
            match issuer.tick(&pool).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => tracing::error!("publication receipt queue unavailable"),
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    tokio::select! { _=telemetry::shutdown_signal()=>(), _=worker=>() }
    Ok(())
}
