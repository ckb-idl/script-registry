use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, State},
    http::{Method, Request},
    middleware::Next,
    response::Response,
};
use redis::AsyncCommands;

use crate::{
    cache,
    error::{AppError, HttpResult},
    state::AppState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateCategory {
    OAuth,
    Publication,
    ArtifactUpload,
    Other,
}

impl RateCategory {
    fn limit(self) -> u64 {
        match self {
            Self::OAuth => 20,
            Self::Publication => 30,
            Self::ArtifactUpload => 10,
            Self::Other => 100,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::OAuth => "oauth",
            Self::Publication => "publication",
            Self::ArtifactUpload => "artifact-upload",
            Self::Other => "other",
        }
    }
}

pub async fn rate_limit(
    State(state): State<AppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> HttpResult<Response> {
    let path = request.uri().path();

    if matches!(path, "/health" | "/health/ready") {
        return Ok(next.run(request).await);
    }

    let category = classify(request.method(), path);
    let principal = principal_key(
        &request,
        state.config.trust_proxy_headers,
        &state.config.trusted_proxy_ips,
    );

    let key = format!("script-registry{}:{}", category.key(), principal);

    let mut redis = state.redis.clone();

    let count = cache::increment_window(&mut redis, &key, 60).await?;

    if count > category.limit() {
        let ttl: i64 = redis.ttl(&key).await?;
        let retry_after = ttl.max(1) as u64;

        return Err(AppError::RateLimitExceeded {
            retry_after_secs: retry_after,
        });
    }

    Ok(next.run(request).await)
}

fn classify(method: &Method, path: &str) -> RateCategory {
    if path.starts_with("/auth/") {
        RateCategory::OAuth
    } else if *method == Method::POST
        && path.starts_with("/namespaces/")
        && path.ends_with("/artifacts")
    {
        RateCategory::ArtifactUpload
    } else if *method != Method::GET && path.starts_with("/namespaces") {
        RateCategory::Publication
    } else {
        RateCategory::Other
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::{RateCategory, classify};

    #[test]
    fn publication_routes_have_cost_appropriate_categories() {
        assert_eq!(
            classify(&Method::POST, "/namespaces/example/artifacts"),
            RateCategory::ArtifactUpload
        );
        assert_eq!(
            classify(&Method::POST, "/namespaces/example/packages"),
            RateCategory::Publication
        );
        assert_eq!(classify(&Method::GET, "/auth/me"), RateCategory::OAuth);
        assert_eq!(classify(&Method::GET, "/openapi.json"), RateCategory::Other);
    }
}

fn principal_key(
    request: &Request<axum::body::Body>,
    trust_proxy_headers: bool,
    trusted_proxy_ips: &[IpAddr],
) -> String {
    // if let Some(AuthPrincipal(user_id)) = request.extensions().get::<AuthPrincipal>() {
    //     return format!("user:{user_id}");
    // }

    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());

    if trust_proxy_headers
        && peer_ip.is_some_and(|peer| trusted_proxy_ips.contains(&peer))
        && let Some(client_ip) = verified_forwarded_client(request, trusted_proxy_ips)
    {
        return format!("ip:{client_ip}");
    }

    if let Some(peer_ip) = peer_ip {
        return format!("ip:{peer_ip}");
    }

    "ip:unknown".to_string()
}

fn verified_forwarded_client(
    request: &Request<axum::body::Body>,
    trusted_proxy_ips: &[IpAddr],
) -> Option<IpAddr> {
    let addresses = request
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|value| value.trim().parse::<IpAddr>().ok())
        .collect::<Vec<_>>();

    // X-Forwarded-For is ordered client-to-proxy. Walk from the immediate
    // proxy toward the client and stop at the first non-proxy address.
    addresses
        .into_iter()
        .rev()
        .find(|address| !trusted_proxy_ips.contains(address))
}
