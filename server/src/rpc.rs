//! Bounded CKB JSON-RPC access and deployment observation.
//!
//! Endpoints are checked against the configured genesis block before use;
//! response bodies, request deadlines, and logged error text are bounded.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ckb_idl_cli::hash::ckb_data_hash;
use ckb_jsonrpc_types::Script as JsonScript;
use ckb_types::prelude::Entity;
use futures_util::StreamExt;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Semaphore;

use crate::{
    config::CkbNetworkConfig,
    verification::{
        BlockObservation, CellStatus, DeploymentEvidence, EvidenceError, Hash32, HashType,
        ObservationState, VerificationFailure,
    },
};

const MAX_RPC_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RpcError {
    #[error("CKB RPC transport failed at {endpoint}: {message}")]
    Transport { endpoint: String, message: String },
    #[error("CKB RPC returned HTTP {status} from {endpoint}")]
    Http { endpoint: String, status: u16 },
    #[error("CKB RPC response from {endpoint} exceeded the {limit}-byte limit")]
    ResponseTooLarge { endpoint: String, limit: usize },
    #[error("CKB RPC response from {endpoint} was malformed: {message}")]
    Malformed { endpoint: String, message: String },
    #[error("CKB RPC method {method} failed: {message}")]
    JsonRpc { method: String, message: String },
    #[error("CKB RPC endpoint {endpoint} has a different genesis hash")]
    GenesisMismatch { endpoint: String },
    #[error("no configured CKB RPC endpoint was usable")]
    NoEndpoint,
    #[error("deployment observation is invalid: {0}")]
    Observation(#[from] EvidenceError),
}

#[derive(Clone)]
pub struct CkbRpcClient {
    http: reqwest::Client,
    endpoints: Arc<Vec<Url>>,
    expected_genesis: Hash32,
    max_response_bytes: usize,
    concurrency: Arc<Semaphore>,
    verified_endpoint: Arc<Mutex<Option<usize>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainTip {
    pub hash: Hash32,
    pub number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionObservation {
    pub status: String,
    pub block_hash: Option<Hash32>,
    pub block_number: Option<u64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellObservation {
    pub status: CellStatus,
    pub data: Option<Vec<u8>>,
    pub type_script: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeploymentTarget {
    pub network: String,
    pub network_genesis_hash: Hash32,
    pub transaction_hash: Hash32,
    pub output_index: u32,
    pub executable_artifact_sha256: Hash32,
    pub hash_type: HashType,
    pub declared_code_hash: Hash32,
}

#[derive(Debug, Serialize)]
struct RpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: Value,
}

#[derive(Debug, PartialEq)]
enum RpcResultValue {
    Missing,
    Null,
    Value(Value),
}

impl Default for RpcResultValue {
    fn default() -> Self {
        Self::Missing
    }
}

impl<'de> Deserialize<'de> for RpcResultValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match Option::<Value>::deserialize(deserializer)? {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    // The explicit state distinguishes an omitted result from JSON null, which
    // CKB uses to report a transaction that is not known.
    #[serde(default)]
    result: RpcResultValue,
    error: Option<RpcErrorBody>,
}

#[derive(Debug, Deserialize)]
struct RpcErrorBody {
    code: i64,
    message: String,
}

impl CkbRpcClient {
    pub fn new(config: &CkbNetworkConfig) -> Result<Self, RpcError> {
        if config.rpc_urls.is_empty() || config.request_timeout.is_zero() {
            return Err(RpcError::NoEndpoint);
        }
        let http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .pool_max_idle_per_host(config.max_concurrency.max(1))
            .build()
            .map_err(|error| RpcError::Transport {
                endpoint: "client".into(),
                message: error.without_url().to_string(),
            })?;
        Ok(Self {
            http,
            endpoints: Arc::new(config.rpc_urls.clone()),
            expected_genesis: Hash32(config.genesis_hash),
            max_response_bytes: MAX_RPC_RESPONSE_BYTES,
            concurrency: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
            verified_endpoint: Arc::new(Mutex::new(None)),
        })
    }

    /// A node is not trusted for verification until its block zero matches the configured network.
    pub async fn verify_genesis(&self) -> Result<(), RpcError> {
        let mut last_error = None;
        for index in 0..self.endpoints.len() {
            match self
                .call_endpoint(index, "get_block_hash", json!(["0x0"]))
                .await
            {
                Ok(value) => match parse_hash_value(&value) {
                    Ok(hash) if hash == self.expected_genesis => {
                        *self.verified_endpoint.lock().expect("endpoint mutex") = Some(index);
                        return Ok(());
                    }
                    Ok(_) => {
                        last_error = Some(RpcError::GenesisMismatch {
                            endpoint: endpoint_identifier(&self.endpoints[index]),
                        })
                    }
                    Err(error) => last_error = Some(error),
                },
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or(RpcError::NoEndpoint))
    }

    pub fn endpoint_identifier(&self) -> String {
        self.verified_endpoint
            .lock()
            .expect("endpoint mutex")
            .and_then(|index| self.endpoints.get(index))
            .map(endpoint_identifier)
            .unwrap_or_else(|| "unverified".into())
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let preferred = *self.verified_endpoint.lock().expect("endpoint mutex");
        if let Some(index) = preferred {
            // Once genesis has selected an endpoint, keep the entire
            // observation on that node. Falling back mid-observation would
            // mix chain views while retaining a single provenance label.
            return self.call_endpoint(index, method, params).await;
        }
        let mut indexes = Vec::with_capacity(self.endpoints.len());
        indexes.extend(0..self.endpoints.len());
        let mut last_error = None;
        for index in indexes {
            if Some(index) != preferred {
                match self
                    .call_endpoint(index, "get_block_hash", json!(["0x0"]))
                    .await
                    .and_then(|value| parse_hash_value(&value))
                {
                    Ok(hash) if hash == self.expected_genesis => {}
                    Ok(_) => {
                        last_error = Some(RpcError::GenesisMismatch {
                            endpoint: endpoint_identifier(&self.endpoints[index]),
                        });
                        continue;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                }
            }
            match self.call_endpoint(index, method, params.clone()).await {
                Ok(value) => {
                    *self.verified_endpoint.lock().expect("endpoint mutex") = Some(index);
                    return Ok(value);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or(RpcError::NoEndpoint))
    }

    async fn call_endpoint(
        &self,
        index: usize,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let endpoint = self.endpoints.get(index).ok_or(RpcError::NoEndpoint)?;
        let endpoint_name = endpoint_identifier(endpoint);
        let _permit = self
            .concurrency
            .acquire()
            .await
            .map_err(|_| RpcError::NoEndpoint)?;
        let response = self
            .http
            .post(endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&RpcRequest {
                jsonrpc: "2.0",
                id: 1,
                method,
                params,
            })
            .send()
            .await
            .map_err(|error| RpcError::Transport {
                endpoint: endpoint_name.clone(),
                message: sanitize(error.without_url().to_string()),
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(RpcError::Http {
                endpoint: endpoint_name,
                status: status.as_u16(),
            });
        }
        let body = bounded_body(response, self.max_response_bytes, endpoint_name.clone()).await?;
        let envelope: RpcEnvelope =
            serde_json::from_slice(&body).map_err(|error| RpcError::Malformed {
                endpoint: endpoint_name.clone(),
                message: sanitize(error.to_string()),
            })?;
        if let Some(error) = envelope.error {
            return Err(RpcError::JsonRpc {
                method: method.into(),
                message: format!("{} ({})", sanitize(error.message), error.code),
            });
        }
        match envelope.result {
            RpcResultValue::Value(value) => Ok(value),
            RpcResultValue::Null => Ok(Value::Null),
            RpcResultValue::Missing => Err(RpcError::Malformed {
                endpoint: endpoint_name,
                message: "response omitted both result and error".into(),
            }),
        }
    }

    pub async fn tip(&self) -> Result<ChainTip, RpcError> {
        let number = parse_hex_u64(
            &self.call("get_tip_block_number", json!([])).await?,
            "tip number",
        )?;
        let hash = parse_hash_value(
            &self
                .call("get_block_hash", json!([format!("0x{number:x}")]))
                .await?,
        )?;
        Ok(ChainTip { hash, number })
    }

    pub async fn block_hash(&self, number: u64) -> Result<Hash32, RpcError> {
        parse_hash_value(
            &self
                .call("get_block_hash", json!([format!("0x{number:x}")]))
                .await?,
        )
    }

    pub async fn transaction(
        &self,
        transaction_hash: Hash32,
    ) -> Result<Option<TransactionObservation>, RpcError> {
        let value = self
            .call("get_transaction", json!([format_hash(transaction_hash)]))
            .await?;
        if value.is_null() {
            return Ok(None);
        }
        let status = value
            .get("tx_status")
            .ok_or_else(|| malformed("transaction omitted tx_status"))?;
        Ok(Some(TransactionObservation {
            status: status
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| malformed("tx_status omitted status"))?
                .into(),
            block_hash: status
                .get("block_hash")
                .filter(|value| !value.is_null())
                .map(parse_hash_value)
                .transpose()?,
            block_number: status
                .get("block_number")
                .filter(|value| !value.is_null())
                .map(|value| parse_hex_u64(value, "block number"))
                .transpose()?,
            reason: status
                .get("reason")
                .and_then(Value::as_str)
                .map(|value| sanitize(value.to_string())),
        }))
    }

    pub async fn live_cell(
        &self,
        transaction_hash: Hash32,
        output_index: u32,
    ) -> Result<CellObservation, RpcError> {
        let value = self.call("get_live_cell", json!([{"tx_hash": format_hash(transaction_hash), "index": format!("0x{output_index:x}")}, true])).await?;
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("live cell omitted status"))?;
        let status = match status {
            "live" => CellStatus::Live,
            "dead" => CellStatus::Dead,
            "unknown" => CellStatus::Unknown,
            other => return Err(malformed(&format!("unknown cell status {other}"))),
        };
        let cell = value.get("cell").filter(|value| !value.is_null());
        let data = cell
            .and_then(|cell| cell.get("data"))
            .filter(|value| !value.is_null())
            .and_then(|data| data.get("content"))
            .map(parse_hex_bytes)
            .transpose()?;
        let type_script = cell
            .and_then(|cell| cell.get("output"))
            .and_then(|output| output.get("type"))
            .filter(|value| !value.is_null())
            .cloned();
        Ok(CellObservation {
            status,
            data,
            type_script,
        })
    }
}

async fn bounded_body(
    response: reqwest::Response,
    limit: usize,
    endpoint: String,
) -> Result<Vec<u8>, RpcError> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(RpcError::ResponseTooLarge { endpoint, limit });
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| RpcError::Transport {
            endpoint: endpoint.clone(),
            message: sanitize(error.without_url().to_string()),
        })?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(RpcError::ResponseTooLarge { endpoint, limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Observe one deployment. This is a snapshot for a registry claim, not an assertion that one RPC node is consensus truth.
pub async fn observe_deployment(
    client: &CkbRpcClient,
    target: &DeploymentTarget,
    executable: &[u8],
    required_confirmations: u64,
    now_unix_secs: u64,
    worker_version: &str,
) -> Result<DeploymentEvidence, RpcError> {
    client.verify_genesis().await?;
    if target.network_genesis_hash != client.expected_genesis {
        return Err(RpcError::GenesisMismatch {
            endpoint: target.network.clone(),
        });
    }
    let policy = crate::verification::ConfirmationPolicy::new(required_confirmations)?;
    let tip = client.tip().await?;
    let mut evidence = base_evidence(
        client,
        target,
        policy.required(),
        now_unix_secs,
        worker_version,
        Some(BlockObservation {
            hash: tip.hash,
            number: tip.number,
        }),
    );
    let tx = client.transaction(target.transaction_hash).await?;
    let Some(tx) = tx else {
        return finish_pending(
            evidence,
            "transaction_not_found",
            "transaction is not known to the selected RPC endpoint",
        );
    };
    match tx.status.as_str() {
        "pending" | "proposed" => {
            return finish_pending(
                evidence,
                "transaction_pending",
                "transaction has not entered the canonical chain",
            );
        }
        "unknown" => {
            evidence.state = ObservationState::Unavailable;
            evidence.failure = Some(failure(
                "transaction_unknown",
                "RPC cannot establish whether the transaction exists",
            ));
            return validate(evidence);
        }
        "rejected" => {
            evidence.state = ObservationState::Failed;
            evidence.failure = Some(failure(
                "transaction_rejected",
                tx.reason.as_deref().unwrap_or("transaction was rejected"),
            ));
            return validate(evidence);
        }
        "committed" => {}
        other => return Err(malformed(&format!("unknown transaction status {other}"))),
    }
    let (Some(block_hash), Some(block_number)) = (tx.block_hash, tx.block_number) else {
        evidence.state = ObservationState::Unavailable;
        evidence.failure = Some(failure(
            "missing_inclusion",
            "committed transaction omitted its inclusion block",
        ));
        return validate(evidence);
    };
    if client.block_hash(block_number).await? != block_hash {
        evidence.state = ObservationState::Reorged;
        evidence.confirmation_count = policy.assess(Some(block_number), tip.number)?.count;
        evidence.failure = Some(failure(
            "noncanonical_inclusion",
            "transaction status points to a block that is no longer canonical",
        ));
        evidence.observed_block = Some(BlockObservation {
            hash: block_hash,
            number: block_number,
        });
        return validate(evidence);
    }
    evidence.observed_block = Some(BlockObservation {
        hash: block_hash,
        number: block_number,
    });
    let assessment = policy.assess(Some(block_number), tip.number)?;
    evidence.confirmation_count = assessment.count;
    evidence.state = assessment.state;
    let cell = client
        .live_cell(target.transaction_hash, target.output_index)
        .await?;
    evidence.cell_status = Some(cell.status);
    if cell.status == CellStatus::Dead {
        evidence.state = ObservationState::Spent;
        evidence.failure = Some(failure("cell_spent", "deployment output is no longer live"));
    } else if cell.status == CellStatus::Unknown {
        evidence.state = ObservationState::Unavailable;
        evidence.failure = Some(failure(
            "cell_unknown",
            "RPC could not establish deployment cell liveness",
        ));
    } else if let Some(bytes) = cell.data {
        let observed = match target.hash_type {
            HashType::Data | HashType::Data1 | HashType::Data2 => ckb_data_hash(&bytes),
            HashType::Type => cell
                .type_script
                .as_ref()
                .ok_or_else(|| malformed("type hash deployment has no type script"))
                .and_then(type_script_hash)?,
        };
        evidence.observed_code_hash = Some(Hash32(observed));
        evidence.observed_hash_type = Some(target.hash_type);
        if bytes != executable {
            evidence.failure = Some(failure(
                "executable_mismatch",
                "live cell bytes do not match the published executable artifact",
            ));
        } else if Hash32(observed) != target.declared_code_hash {
            evidence.failure = Some(failure(
                "script_identity_mismatch",
                "resolved cell identity does not match the registered deployment",
            ));
        }
    } else {
        evidence.state = ObservationState::Unavailable;
        evidence.failure = Some(failure(
            "cell_data_missing",
            "RPC omitted cell data needed for executable verification",
        ));
    }
    validate(evidence)
}

fn validate(evidence: DeploymentEvidence) -> Result<DeploymentEvidence, RpcError> {
    evidence.validate()?;
    Ok(evidence)
}
fn finish_pending(
    mut evidence: DeploymentEvidence,
    code: &str,
    message: &str,
) -> Result<DeploymentEvidence, RpcError> {
    evidence.state = ObservationState::Pending;
    evidence.failure = Some(failure(code, message));
    validate(evidence)
}
fn base_evidence(
    client: &CkbRpcClient,
    target: &DeploymentTarget,
    required: std::num::NonZeroU64,
    now: u64,
    worker_version: &str,
    tip: Option<BlockObservation>,
) -> DeploymentEvidence {
    DeploymentEvidence {
        schema_version: 1,
        network: target.network.clone(),
        network_genesis_hash: target.network_genesis_hash,
        transaction_hash: target.transaction_hash,
        output_index: target.output_index,
        executable_artifact_sha256: target.executable_artifact_sha256,
        state: ObservationState::Pending,
        observed_block: None,
        observed_tip: tip,
        confirmation_count: 0,
        required_confirmations: required,
        observed_code_hash: None,
        observed_hash_type: None,
        cell_status: None,
        spent_by_transaction_hash: None,
        observed_at_unix_secs: now,
        checked_at_unix_secs: now,
        rpc_endpoint_identifier: client.endpoint_identifier(),
        worker_version: worker_version.into(),
        failure: None,
    }
}

fn type_script_hash(value: &Value) -> Result<[u8; 32], RpcError> {
    let script: JsonScript = serde_json::from_value(value.clone())
        .map_err(|error| malformed(&format!("invalid type script: {error}")))?;
    let packed: ckb_types::packed::Script = script.into();
    packed
        .calc_script_hash()
        .as_slice()
        .try_into()
        .map_err(|_| malformed("type script hash was not 32 bytes"))
}
fn parse_hash_value(value: &Value) -> Result<Hash32, RpcError> {
    let bytes = parse_hex_bytes(value)?;
    bytes
        .try_into()
        .map(Hash32)
        .map_err(|_| malformed("hash must contain exactly 32 bytes"))
}
fn parse_hex_bytes(value: &Value) -> Result<Vec<u8>, RpcError> {
    let text = value
        .as_str()
        .ok_or_else(|| malformed("expected a 0x-prefixed hex string"))?;
    let encoded = text
        .strip_prefix("0x")
        .ok_or_else(|| malformed("hex value must begin with 0x"))?;
    if encoded.len() % 2 != 0 {
        return Err(malformed("hex value has odd length"));
    }
    hex::decode(encoded).map_err(|error| malformed(&format!("invalid hex value: {error}")))
}
fn parse_hex_u64(value: &Value, field: &str) -> Result<u64, RpcError> {
    let text = value
        .as_str()
        .ok_or_else(|| malformed(&format!("{field} is not a hex string")))?;
    let encoded = text
        .strip_prefix("0x")
        .ok_or_else(|| malformed(&format!("{field} is not 0x-prefixed")))?;
    u64::from_str_radix(encoded, 16)
        .map_err(|error| malformed(&format!("invalid {field}: {error}")))
}
fn format_hash(hash: Hash32) -> String {
    format!("0x{}", hex::encode(hash.0))
}
fn endpoint_identifier(url: &Url) -> String {
    url.host_str().unwrap_or("unknown-endpoint").into()
}
fn sanitize(message: String) -> String {
    message
        .chars()
        .filter(|character| !character.is_control())
        .take(512)
        .collect()
}
fn malformed(message: &str) -> RpcError {
    RpcError::Malformed {
        endpoint: "response".into(),
        message: sanitize(message.into()),
    }
}
fn failure(code: &str, message: &str) -> VerificationFailure {
    VerificationFailure {
        code: code.into(),
        message: sanitize(message.into()),
    }
}
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Json, routing::post};

    async fn mock_rpc(Json(request): Json<Value>) -> Json<Value> {
        let method = request["method"].as_str().unwrap_or_default();
        let result = match method {
            "get_block_hash" if request["params"][0] == "0x0" => {
                Value::String(format_hash(Hash32([0x11; 32])))
            }
            "get_block_hash" => Value::String(format_hash(Hash32([0x22; 32]))),
            "get_tip_block_number" => Value::String("0x2".into()),
            "get_transaction" => json!({
                "transaction": {},
                "tx_status": {
                    "status": "committed",
                    "block_hash": format_hash(Hash32([0x22; 32])),
                    "block_number": "0x2"
                }
            }),
            "get_live_cell" => json!({
                "status": "live",
                "cell": {
                    "data": { "content": "0x0102" },
                    "output": { "type": null }
                }
            }),
            _ => Value::Null,
        };
        Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
    }

    async fn test_client() -> (CkbRpcClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", post(mock_rpc)))
                .await
                .unwrap();
        });
        let config = CkbNetworkConfig {
            slug: "ckb_testnet".into(),
            display_name: "test".into(),
            genesis_hash: [0x11; 32],
            rpc_urls: vec![Url::parse(&format!("http://{address}/")).unwrap()],
            request_timeout: Duration::from_secs(2),
            max_concurrency: 1,
            poll_interval: Duration::from_secs(1),
            required_confirmations: 1,
            reorg_recheck_depth: 1,
            max_retry_attempts: 1,
        };
        (CkbRpcClient::new(&config).unwrap(), server)
    }

    #[test]
    fn parses_hex_values_strictly() {
        assert_eq!(parse_hex_u64(&json!("0x2a"), "number").unwrap(), 42);
        assert!(parse_hex_bytes(&json!("0x0")).is_err());
        assert!(parse_hash_value(&json!("0x00")).is_err());
    }
    #[test]
    fn type_hash_uses_ckb_script_hash() {
        let value =
            json!({"code_hash": format_hash(Hash32([1; 32])), "hash_type": "data", "args": "0x"});
        assert_ne!(type_script_hash(&value).unwrap(), [0; 32]);
    }
    #[test]
    fn endpoint_identifier_is_non_secret() {
        let url = Url::parse("https://example.invalid/private/rpc").unwrap();
        assert_eq!(endpoint_identifier(&url), "example.invalid");
    }

    #[test]
    fn rpc_envelope_distinguishes_missing_and_null_results() {
        let missing: RpcEnvelope = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
        }))
        .unwrap();
        assert_eq!(missing.result, RpcResultValue::Missing);

        let explicit_null: RpcEnvelope = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": null,
        }))
        .unwrap();
        assert_eq!(explicit_null.result, RpcResultValue::Null);
    }

    #[tokio::test]
    async fn verifies_genesis_and_observes_live_executable() {
        let (client, server) = test_client().await;
        let executable = vec![1, 2];
        let target = DeploymentTarget {
            network: "ckb_testnet".into(),
            network_genesis_hash: Hash32([0x11; 32]),
            transaction_hash: Hash32([0x33; 32]),
            output_index: 0,
            executable_artifact_sha256: Hash32([0x55; 32]),
            hash_type: HashType::Data,
            declared_code_hash: Hash32(ckb_data_hash(&executable)),
        };
        let evidence = observe_deployment(&client, &target, &executable, 1, 100, "test-worker")
            .await
            .unwrap();
        assert_eq!(evidence.state, ObservationState::Confirmed);
        assert_eq!(evidence.cell_status, Some(CellStatus::Live));
        assert_eq!(evidence.confirmation_count, 1);
        assert_eq!(client.endpoint_identifier(), "127.0.0.1");
        server.abort();
    }

    #[tokio::test]
    async fn rejects_a_different_genesis_before_observing() {
        let (client, server) = test_client().await;
        let mut client = client;
        client.expected_genesis = Hash32([0x44; 32]);
        assert!(matches!(
            client.verify_genesis().await,
            Err(RpcError::GenesisMismatch { .. })
        ));
        server.abort();
    }
}
