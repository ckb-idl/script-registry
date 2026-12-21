//! GitHub identity discovery. A match is never a registry permission.
pub mod issuance;
#[cfg(feature = "vellum-issuer")]
pub mod issuer;
use std::{collections::HashSet, sync::LazyLock, time::Duration};

use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::{AppError, HttpResult};

const MAX_RESPONSE_BYTES: usize = 128 * 1024;
static HTTP: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
});

#[derive(Debug, Clone, Copy)]
pub enum VellumEndpoint {
    Public,
    Loopback(u16),
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct VellumProfile {
    pub did: String,
    pub profile_url: String,
    pub reputation: u16,
    pub verified_at: i64,
    pub evaluated_at: i64,
    pub policy_version: String,
    pub network: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lookup {
    ok: bool,
    version: String,
    network: String,
    platform: String,
    account_id: String,
    evaluated_at: i64,
    policy_version: String,
    matches: Vec<Identity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    did: String,
    reputation: u16,
    verified_at: i64,
}

pub(crate) fn valid_did(did: &str) -> bool {
    did.strip_prefix("did:ckb:").is_some_and(|args| {
        args.len() == 32
            && args
                .bytes()
                .all(|b| b.is_ascii_lowercase() || matches!(b, b'2'..=b'7'))
    })
}

fn valid_subject(subject: &str) -> bool {
    !subject.starts_with('0')
        && subject.bytes().all(|b| b.is_ascii_digit())
        && matches!(subject.parse::<u64>(), Ok(1..=9_007_199_254_740_991))
}

fn invalid() -> AppError {
    AppError::UpstreamInvalidResponse("Vellum".into())
}

fn unavailable() -> AppError {
    AppError::ServiceUnavailable("Vellum lookup unavailable".into())
}

impl VellumEndpoint {
    pub(crate) async fn profiles(self, subject: &str) -> HttpResult<Vec<VellumProfile>> {
        if !valid_subject(subject) {
            return Err(AppError::Conflict("GitHub account ID unavailable".into()));
        }
        let origin = match self {
            Self::Public => "https://usevellum.xyz".to_owned(),
            Self::Loopback(port) => format!("http://127.0.0.1:{port}"),
        };
        let mut response = HTTP
            .as_ref()
            .map_err(|_| unavailable())?
            .get(format!("{origin}/api/resolve/github/{subject}"))
            .send()
            .await
            .map_err(|_| unavailable())?;
        if response.status() != StatusCode::OK {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(invalid());
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_profiles(&bytes, subject, OffsetDateTime::now_utc().unix_timestamp())
    }
}

fn parse_profiles(bytes: &[u8], subject: &str, now: i64) -> HttpResult<Vec<VellumProfile>> {
    let result: Lookup = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    // Vellum refreshes its index every minute. Allow clock skew and one refresh interval.
    if !result.ok
        || result.version != "1"
        || result.network != "ckb_testnet"
        || result.platform != "github"
        || result.account_id != subject
        || !(now - 120..=now + 30).contains(&result.evaluated_at)
        || result.policy_version.trim().is_empty()
        || result.policy_version.len() > 128
    {
        return Err(invalid());
    }
    let mut seen = HashSet::new();
    result
        .matches
        .into_iter()
        .map(|item| {
            if !valid_did(&item.did)
                || !seen.insert(item.did.clone())
                || item.reputation > 1000
                || !(1..=result.evaluated_at).contains(&item.verified_at)
            {
                return Err(invalid());
            }
            Ok(VellumProfile {
                profile_url: format!(
                    "https://usevellum.xyz/profile/{}",
                    item.did.replace(':', "%3A")
                ),
                did: item.did,
                reputation: item.reputation,
                verified_at: item.verified_at,
                evaluated_at: result.evaluated_at,
                policy_version: result.policy_version.clone(),
                network: result.network.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const NOW: i64 = 1_797_000_000;

    fn sample() -> Value {
        json!({
            "ok": true, "version": "1", "network": "ckb_testnet", "accountId": "42",
            "platform": "github", "evaluatedAt": NOW, "policyVersion": "vellum.reputation.v9",
            "matches": [{"did": "did:ckb:ceirceirceirceirceirceirceirceir", "reputation": 0,
                "verifiedAt": NOW - 1}]
        })
    }

    fn parse(value: Value) -> HttpResult<Vec<VellumProfile>> {
        parse_profiles(&serde_json::to_vec(&value).unwrap(), "42", NOW)
    }

    #[test]
    fn accepts_only_stable_github_ids() {
        for subject in [
            "",
            "0",
            "00",
            "+1",
            " 1",
            "42/1",
            "builder",
            "9007199254740992",
        ] {
            assert!(!valid_subject(subject));
        }
        for subject in ["1", "9007199254740991"] {
            assert!(valid_subject(subject));
        }
    }

    #[test]
    fn empty_and_zero_score_are_valid_results() {
        let mut value = sample();
        let profile = parse(value.clone()).unwrap().pop().unwrap();
        assert_eq!(profile.reputation, 0);
        assert_eq!(
            profile.profile_url,
            "https://usevellum.xyz/profile/did%3Ackb%3Aceirceirceirceirceirceirceirceir"
        );
        value["matches"] = json!([]);
        assert!(parse(value).unwrap().is_empty());
    }

    #[test]
    fn rejects_wrong_context_and_stale_responses() {
        for (key, bad) in [
            ("ok", json!(false)),
            ("version", json!("2")),
            ("network", json!("ckb")),
            ("accountId", json!("41")),
            ("platform", json!("discord")),
            ("policyVersion", json!("")),
            ("evaluatedAt", json!(NOW - 121)),
            ("evaluatedAt", json!(NOW + 31)),
            ("matches", Value::Null),
        ] {
            let mut value = sample();
            value[key] = bad;
            assert_eq!(parse(value).unwrap_err().status_code(), 502, "{key}");
        }
    }

    #[test]
    fn never_returns_partial_or_duplicate_matches() {
        for (key, bad) in [
            ("did", json!("did:ckb:bad")),
            ("did", json!("did:ckb:CEIRCEIRCEIRCEIRCEIRCEIRCEIRCEIR")),
            ("verifiedAt", json!(0)),
            ("verifiedAt", json!(NOW + 1)),
            ("reputation", json!(1001)),
            ("reputation", json!(-1)),
            ("reputation", json!("10")),
        ] {
            let mut value = sample();
            value["matches"][0][key] = bad;
            assert!(parse(value).is_err(), "{key}");
        }
        let mut value = sample();
        let item = value["matches"][0].clone();
        value["matches"] = json!([item, item]);
        assert!(parse(value).is_err());
    }
}
