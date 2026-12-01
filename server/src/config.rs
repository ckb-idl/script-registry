use redis::{IntoConnectionInfo, RedisConnectionInfo};
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use std::{env, fmt, net::IpAddr, str::FromStr};

use crate::error::{AppError, HttpResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeEnv {
    Production,
    Development,
    Staging,
}

impl NodeEnv {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "production" => Some(Self::Production),
            "development" => Some(Self::Development),
            "staging" => Some(Self::Staging),
            _ => None,
        }
    }

    pub fn is_production(self) -> bool {
        matches!(self, Self::Production)
    }
}

#[derive(Clone)]
pub struct Config {
    pub node_env: NodeEnv,
    pub port: u16,
    pub db_host: String,
    pub db_port: u16,
    pub db_user: String,
    pub db_password: String,
    pub db_name: String,
    pub db_ssl: bool,
    pub redis_host: String,
    pub redis_port: u16,
    pub redis_password: Option<String>,
    pub redis_tls: bool,
    pub trust_proxy_headers: bool,
    pub trusted_proxy_ips: Vec<IpAddr>,
    pub redis_default_ttl: u64,
    pub jwt_access_secret: String,
    pub github_oauth_client_id: String,
    pub github_oauth_client_secret: String,
    pub github_oauth_callback_url: String,
    pub storage_provider: String,
    pub object_store_dir: String,
    pub storage_bucket: String,
    pub storage_region: String,
    pub storage_endpoint: Option<String>,
    pub storage_access_key_id: Option<String>,
    pub storage_secret_access_key: Option<String>,
    pub storage_public_base_url: String,
    pub cors_origin: String,
    pub app_version: String,
    pub jobs_redis_db: u8,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("node_env", &self.node_env)
            .field("port", &self.port)
            .field("db_host", &self.db_host)
            .field("db_port", &self.db_port)
            .field("db_user", &self.db_user)
            .field("db_password", &"[REDACTED]")
            .field("db_name", &self.db_name)
            .field("db_ssl", &self.db_ssl)
            .field("redis_host", &self.redis_host)
            .field("redis_port", &self.redis_port)
            .field(
                "redis_password",
                &self.redis_password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("redis_tls", &self.redis_tls)
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("trusted_proxy_ips", &self.trusted_proxy_ips)
            .field("redis_default_ttl", &self.redis_default_ttl)
            .field("jwt_access_secret", &"[REDACTED]")
            .field("github_oauth_client_id", &self.github_oauth_client_id)
            .field("github_oauth_client_secret", &"[REDACTED]")
            .field("github_oauth_callback_url", &self.github_oauth_callback_url)
            .field("storage_provider", &self.storage_provider)
            .field("object_store_dir", &self.object_store_dir)
            .field("storage_bucket", &self.storage_bucket)
            .field("storage_region", &self.storage_region)
            .field("storage_endpoint", &self.storage_endpoint)
            .field(
                "storage_access_key_id",
                &self.storage_access_key_id.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "storage_secret_access_key",
                &self
                    .storage_secret_access_key
                    .as_ref()
                    .map(|_| "[REDACTED]"),
            )
            .field("storage_public_base_url", &self.storage_public_base_url)
            .field("cors_origin", &self.cors_origin)
            .field("app_version", &self.app_version)
            .field("jobs_redis_db", &self.jobs_redis_db)
            .finish()
    }
}

impl Config {
    pub fn from_env() -> HttpResult<Self> {
        dotenvy::dotenv().ok();

        let node_env = match env::var("NODE_ENV") {
            Ok(value) => NodeEnv::parse(&value).ok_or_else(|| {
                AppError::Config(format!(
                    "NODE_ENV must be one of: production, development, staging; got '{value}'"
                ))
            })?,
            Err(env::VarError::NotPresent) => NodeEnv::Development,
            Err(error) => {
                return Err(AppError::Config(format!(
                    "NODE_ENV could not be read: {error}"
                )));
            }
        };

        let port = optional_parse("PORT", 3000)?;
        let db_host = required("DATABASE_HOST")?;
        let db_port = optional_parse("DATABASE_PORT", 5432)?;
        let db_user = required("DATABASE_USER")?;
        let db_password = required("DATABASE_PASSWORD")?;
        let db_name = required("DATABASE_NAME")?;
        let db_ssl = optional_parse("DATABASE_SSL", false)?;

        let redis_host = required("REDIS_HOST")?;
        let redis_port = optional_parse("REDIS_PORT", 6380)?;
        let redis_password = optional("REDIS_PASSWORD");
        let redis_tls = optional_parse("REDIS_TLS", false)?;
        let trust_proxy_headers = optional_parse("TRUST_PROXY_HEADERS", false)?;
        let trusted_proxy_ips = parse_trusted_proxy_ips()?;
        if trust_proxy_headers && trusted_proxy_ips.is_empty() {
            return Err(AppError::Config(
                "TRUSTED_PROXY_IPS is required when TRUST_PROXY_HEADERS=true".to_string(),
            ));
        }
        let redis_default_ttl = optional_parse("REDIS_DEFAULT_TTL", 900_u64)?;

        let jwt_access_secret = required("JWT_ACCESS_SECRET")?;
        if jwt_access_secret.chars().count() < 32 {
            return Err(AppError::Config(
                "JWT_ACCESS_SECRET must be at least 32 characters".to_string(),
            ));
        }

        let github_oauth_client_id = required("GITHUB_OAUTH_CLIENT_ID")?;
        let github_oauth_client_secret = required("GITHUB_OAUTH_CLIENT_SECRET")?;
        let github_oauth_callback_url = required("GITHUB_OAUTH_CALLBACK_URL")?;

        for (name, value) in [
            ("JWT_ACCESS_SECRET", &jwt_access_secret),
            ("GITHUB_OAUTH_CLIENT_ID", &github_oauth_client_id),
            ("GITHUB_OAUTH_CLIENT_SECRET", &github_oauth_client_secret),
        ] {
            reject_local_development_value(node_env, name, value)?;
        }

        let storage_provider = env::var("STORAGE_PROVIDER")
            .unwrap_or_else(|_| "local".to_string())
            .trim()
            .to_ascii_lowercase();
        if !matches!(storage_provider.as_str(), "local" | "s3_compat") {
            return Err(AppError::Config(format!(
                "STORAGE_PROVIDER must be 'local' or 's3_compat', got '{storage_provider}'"
            )));
        }

        let object_store_dir =
            optional("OBJECT_STORE_DIR").unwrap_or_else(|| ".local/object-storage".to_string());
        let storage_bucket = optional("STORAGE_BUCKET").unwrap_or_default();
        let storage_region = optional("STORAGE_REGION").unwrap_or_else(|| "us-east-1".to_string());
        if storage_provider != "local" && storage_bucket.is_empty() {
            return Err(AppError::Config(
                "STORAGE_BUCKET is required when STORAGE_PROVIDER is not local".to_string(),
            ));
        }

        let storage_access_key_id = optional("STORAGE_ACCESS_KEY_ID");
        let storage_secret_access_key = optional("STORAGE_SECRET_ACCESS_KEY");

        let storage_public_base_url = required_url("STORAGE_PUBLIC_BASE_URL")?;
        let storage_endpoint = optional_url("STORAGE_ENDPOINT")?;
        if let Some(endpoint) = &storage_endpoint
            && reqwest::Url::parse(endpoint)
                .map_err(|error| {
                    AppError::Config(format!("STORAGE_ENDPOINT must be a valid URL: {error}"))
                })?
                .scheme()
                != "https"
        {
            return Err(AppError::Config(
                "STORAGE_ENDPOINT must use HTTPS".to_string(),
            ));
        }

        let jobs_redis_db = optional_parse("JOBS_REDIS_DB", 2_u8)?;

        let cors_origin = optional_parse("CORS_ORIGIN", "*".to_string())?;
        let app_version = env!("CARGO_PKG_VERSION").to_string();

        Ok(Self {
            node_env,
            port,
            db_host,
            db_port,
            db_user,
            db_password,
            db_name,
            db_ssl,
            redis_host,
            redis_port,
            redis_password,
            redis_tls,
            trust_proxy_headers,
            trusted_proxy_ips,
            redis_default_ttl,
            jwt_access_secret,
            github_oauth_client_id,
            github_oauth_client_secret,
            github_oauth_callback_url,
            storage_provider,
            object_store_dir,
            storage_bucket,
            storage_region,
            storage_endpoint,
            storage_access_key_id,
            storage_secret_access_key,
            storage_public_base_url,
            cors_origin,
            app_version,
            jobs_redis_db,
        })
    }

    pub fn postgres_url(&self) -> String {
        let sslmode = if self.db_ssl { "require" } else { "disable" };
        format!(
            "postgres://{}:{}@{}:{}/{}?sslmode={sslmode}",
            self.db_user, self.db_password, self.db_host, self.db_port, self.db_name
        )
    }

    pub fn postgres_connection_options(&self) -> HttpResult<PgConnectOptions> {
        let ssl_mode = if self.db_ssl {
            PgSslMode::Require
        } else {
            PgSslMode::Allow
        };
        Ok(PgConnectOptions::new()
            .host(&self.db_host)
            .port(self.db_port)
            .username(&self.db_user)
            .password(&self.db_password)
            .database(&self.db_name)
            .ssl_mode(ssl_mode))
    }

    pub fn redis_connection_info(&self) -> HttpResult<redis::ConnectionInfo> {
        let address = if self.redis_tls {
            redis::ConnectionAddr::TcpTls {
                host: self.redis_host.clone(),
                port: self.redis_port,
                insecure: false,
                tls_params: None,
            }
        } else {
            redis::ConnectionAddr::Tcp(self.redis_host.clone(), self.redis_port)
        };

        let mut settings = RedisConnectionInfo::default();

        if let Some(password) = &self.redis_password {
            settings = settings.set_password(password);
        }

        let info = address
            .into_connection_info()
            .map_err(|err| AppError::Config(err.to_string()))?
            .set_redis_settings(settings);

        Ok(info)
    }
}

fn required(name: &str) -> Result<String, AppError> {
    optional(name).ok_or_else(|| AppError::Config(format!("{name} is required")))
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn reject_local_development_value(
    node_env: NodeEnv,
    name: &str,
    value: &str,
) -> Result<(), AppError> {
    if node_env.is_production() && value.starts_with("local-development") {
        return Err(AppError::Config(format!(
            "{name} must not use a local-development value when NODE_ENV=production"
        )));
    }

    Ok(())
}

fn parse_trusted_proxy_ips() -> Result<Vec<IpAddr>, AppError> {
    let Some(value) = optional("TRUSTED_PROXY_IPS") else {
        return Ok(Vec::new());
    };

    value
        .split(',')
        .map(str::trim)
        .map(|value| {
            value.parse::<IpAddr>().map_err(|error| {
                AppError::Config(format!(
                    "TRUSTED_PROXY_IPS has invalid IP '{value}': {error}"
                ))
            })
        })
        .collect()
}

fn optional_parse<T>(name: &str, default: T) -> HttpResult<T>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => {
            Err(AppError::Config(format!("{name} cannot be empty")))
        }
        Ok(value) => value.parse::<T>().map_err(|error| {
            AppError::Config(format!("{name} has invalid value '{value}': {error}"))
        }),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(AppError::Config(format!(
            "{name} could not be read: {error}"
        ))),
    }
}

fn required_url(name: &str) -> Result<String, AppError> {
    let value = required(name)?;
    reqwest::Url::parse(&value)
        .map(|_| value.clone())
        .map_err(|error| AppError::Config(format!("{name} must be a valid URL: {error}")))
}

fn optional_url(name: &str) -> Result<Option<String>, AppError> {
    let Some(value) = optional(name) else {
        return Ok(None);
    };
    reqwest::Url::parse(&value)
        .map(|_| Some(value.clone()))
        .map_err(|error| AppError::Config(format!("{name} must be a valid URL: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_env_parse_rejects_unknown_values() {
        assert_eq!(NodeEnv::parse("production"), Some(NodeEnv::Production));
        assert_eq!(NodeEnv::parse("development"), Some(NodeEnv::Development));
        assert_eq!(NodeEnv::parse("staging"), Some(NodeEnv::Staging));
        assert_eq!(NodeEnv::parse("production-ish"), None);
    }

    #[test]
    fn production_rejects_local_development_secrets() {
        assert!(
            reject_local_development_value(
                NodeEnv::Production,
                "JWT_ACCESS_SECRET",
                "local-development-secret"
            )
            .is_err()
        );
        assert!(
            reject_local_development_value(
                NodeEnv::Development,
                "JWT_ACCESS_SECRET",
                "local-development-secret"
            )
            .is_ok()
        );
    }
}
