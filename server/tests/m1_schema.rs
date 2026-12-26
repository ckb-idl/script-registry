use std::{env, fs, net::IpAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Json,
    http::{Request, StatusCode},
    routing::post,
};
use ckb_idl_cli::hash::ckb_data_hash;
use object_store::{ObjectStoreExt, local::LocalFileSystem};
use script_registry_server::db::database;
use script_registry_server::jobs::{
    JobOutcome, claim_next, complete, complete_with_evidence_and_supersession,
    schedule_stale_revalidations,
};
use script_registry_server::verification::{
    BlockObservation, CellStatus, DeploymentEvidence, Hash32, HashType, ObservationState,
    VerificationFailure,
};
use script_registry_server::{
    artifacts::{
        ArtifactError, ArtifactInput, ArtifactKind, ArtifactLimits, ArtifactService,
        EXECUTABLE_MEDIA_TYPE,
    },
    auth::oauth::{PendingAuthorization, store_pending_authorization, take_pending_authorization},
    auth::{GitHubIdentity, PublisherStatus, publishers::upsert_github_publisher},
    storage::{ArtifactStorageError, artifact_path, get_exact},
};
use script_registry_server::{
    auth::{NamespacePermission, authorization::require_namespace_permission},
    config::{CkbConfig, CkbNetworkConfig},
    rpc::CkbRpcClient,
    verification_worker::VerificationWorker,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Error, PgPool};
use std::num::NonZeroU64;
use tower::ServiceExt;
use uuid::Uuid;

use script_registry_server::{
    app::build_app,
    auth::session::create_session,
    config::{Config, NodeEnv},
    state::AppState,
};

#[path = "support/vellum.rs"]
mod vellum;

fn test_database_url() -> Option<String> {
    let url = env::var("TEST_DATABASE_URL").ok()?;
    let parsed = reqwest::Url::parse(&url).expect("TEST_DATABASE_URL must be a PostgreSQL URL");

    assert_eq!(
        parsed.path().trim_start_matches('/'),
        "script_registry_test",
        "M1 schema tests only reset the dedicated script_registry_test database"
    );

    Some(url)
}

fn test_redis_url() -> Option<String> {
    env::var("TEST_REDIS_URL").ok()
}

fn test_ckb_config() -> CkbConfig {
    let bytes = [0u8; 32];
    let testnet_config = CkbNetworkConfig {
        slug: "testnet".to_string(),
        display_name: "ckb_testnet".to_string(),
        genesis_hash: bytes,
        rpc_urls: Vec::new(),
        request_timeout: Duration::from_secs(10),
        max_concurrency: 3,
        poll_interval: Duration::from_secs(2),
        required_confirmations: 3,
        reorg_recheck_depth: 4,
        max_retry_attempts: 5,
    };
    CkbConfig {
        testnet: testnet_config,
    }
}

fn test_config() -> Config {
    Config {
        ckb: test_ckb_config(),
        node_env: NodeEnv::Development,
        port: 3000,
        db_host: "127.0.0.1".to_string(),
        db_port: 5432,
        db_user: "registry".to_string(),
        db_password: "registry-test-password".to_string(),
        db_name: "script_registry_test".to_string(),
        db_ssl: false,
        redis_host: "127.0.0.1".to_string(),
        redis_port: 6379,
        redis_password: None,
        redis_tls: false,
        trust_proxy_headers: false,
        trusted_proxy_ips: Vec::<IpAddr>::new(),
        redis_default_ttl: 900,
        github_oauth_client_id: "test-client".to_string(),
        github_oauth_client_secret: "test-secret".to_string(),
        github_oauth_callback_url: "http://localhost:3000/auth/github/callback".to_string(),
        storage_provider: "local".to_string(),
        object_store_dir: ".local/test-object-storage".to_string(),
        storage_bucket: String::new(),
        storage_region: "us-east-1".to_string(),
        storage_endpoint: None,
        storage_access_key_id: None,
        storage_secret_access_key: None,
        storage_public_base_url: "http://localhost:3000".to_string(),
        cors_origin: "*".to_string(),
        app_version: "test".to_string(),
        jobs_redis_db: 2,
        verification_worker_id: "test-worker".to_string(),
        verification_lease_secs: 60,
        verification_worker_concurrency: 1,
    }
}

async fn reset_database(pool: &PgPool) {
    let current_database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .expect("read current test database");
    assert_eq!(
        current_database, "script_registry_test",
        "refusing to reset an effective database other than script_registry_test"
    );

    sqlx::query("DROP SCHEMA public CASCADE")
        .execute(pool)
        .await
        .expect("drop test schema");
    sqlx::query("CREATE SCHEMA public")
        .execute(pool)
        .await
        .expect("create test schema");
    database::run_migrations(pool)
        .await
        .expect("run M1 migrations");
}

fn assert_database_error(error: Error, code: &str, constraint: &str) {
    let Error::Database(database_error) = error else {
        panic!("expected a database error, got {error:?}");
    };

    assert_eq!(database_error.code().as_deref(), Some(code));
    assert_eq!(database_error.constraint(), Some(constraint));
}

fn artifact_storage_key(sha256: &[u8]) -> String {
    let hex = hex::encode(sha256);
    format!("sha256/{}/{}/{}", &hex[..2], &hex[2..4], hex)
}

async fn pending_ckb_rpc(Json(request): Json<Value>) -> Json<Value> {
    let method = request["method"].as_str().unwrap_or_default();
    let result = match method {
        "get_block_hash" if request["params"][0] == "0x0" => {
            Value::String(format!("0x{}", "33".repeat(32)))
        }
        "get_block_hash" => Value::String(format!("0x{}", "11".repeat(32))),
        "get_tip_block_number" => Value::String("0x1".into()),
        "get_transaction" => json!({
            "transaction": {},
            "tx_status": { "status": "pending" }
        }),
        _ => Value::Null,
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
}

fn integration_canonical_idl() -> &'static [u8] {
    br#"{"idl_version":"0.1.0","interfaces":[{"encoding":{"id":"ckb-idl-linear-0.1.0"},"fields":[{"name":"preimage","required":true,"type":"bytes"}],"id":"lock_witness","kind":"witness_args.lock"}]}"#
}

fn integration_bound_executable() -> Vec<u8> {
    let mut bytes = b"bound integration executable".to_vec();
    let digest: [u8; 32] = Sha256::digest(integration_canonical_idl()).into();
    bytes.extend_from_slice(&[1, 0]);
    bytes.extend_from_slice(&digest);
    bytes.extend_from_slice(&34_u32.to_le_bytes());
    bytes.extend_from_slice(b"CKBIDL\0\0");
    bytes
}

async fn bound_ckb_rpc(Json(request): Json<Value>) -> Json<Value> {
    let method = request["method"].as_str().unwrap_or_default();
    let result = match method {
        "get_block_hash" if request["params"][0] == "0x0" => {
            Value::String(format!("0x{}", "33".repeat(32)))
        }
        "get_block_hash" => Value::String(format!("0x{}", "11".repeat(32))),
        "get_tip_block_number" => Value::String("0x1".into()),
        "get_transaction" => json!({
            "transaction": {},
            "tx_status": {
                "status": "committed",
                "block_hash": format!("0x{}", "11".repeat(32)),
                "block_number": "0x1"
            }
        }),
        "get_live_cell" => json!({
            "status": "live",
            "cell": {
                "data": { "content": format!("0x{}", hex::encode(integration_bound_executable())) },
                "output": { "type": null }
            }
        }),
        _ => Value::Null,
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
}

// Run within the existing suite: separate tests must not race its schema reset.
async fn network_bootstrap_preserves_identity(pool: &PgPool) {
    use script_registry_server::error::AppError;

    let mut network = test_ckb_config().testnet;
    network.slug = "bootstrap_testnet".to_string();
    network.display_name = "Bootstrap test network".to_string();
    network.genesis_hash = [0x77; 32];

    database::ensure_network(pool, &network)
        .await
        .expect("first startup creates the network");
    let original: (Uuid, String, Vec<u8>) =
        sqlx::query_as("SELECT id, display_name, genesis_hash FROM networks WHERE slug = $1")
            .bind(&network.slug)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(original.1, network.display_name);
    assert_eq!(original.2, network.genesis_hash.to_vec());

    database::ensure_network(pool, &network)
        .await
        .expect("matching existing identity is reusable");
    let repeated: (Uuid, String, Vec<u8>) =
        sqlx::query_as("SELECT id, display_name, genesis_hash FROM networks WHERE slug = $1")
            .bind(&network.slug)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(repeated, original, "restart must preserve the network row");

    let mut mismatch = network.clone();
    mismatch.genesis_hash = [0x88; 32];
    let error = database::ensure_network(pool, &mismatch)
        .await
        .expect_err("a conflicting configured genesis must fail startup");
    assert!(matches!(error, AppError::Config(ref message) if message.contains(&network.slug)));

    let mut alias = network.clone();
    alias.slug = "bootstrap_alias".to_string();
    let error = database::ensure_network(pool, &alias)
        .await
        .expect_err("one genesis cannot acquire another network identity");
    assert!(matches!(error, AppError::Conflict(_)));
    let alias_count: i64 = sqlx::query_scalar("SELECT count(*) FROM networks WHERE slug = $1")
        .bind(&alias.slug)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        alias_count, 0,
        "rejected bootstrap must not insert an alias"
    );
    let preserved: (Uuid, String, Vec<u8>) =
        sqlx::query_as("SELECT id, display_name, genesis_hash FROM networks WHERE slug = $1")
            .bind(&network.slug)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        preserved, original,
        "failed bootstrap must preserve identity"
    );

    let mut concurrent = network.clone();
    concurrent.slug = "bootstrap_concurrent".to_string();
    concurrent.genesis_hash = [0x99; 32];
    let (first, second) = tokio::join!(
        database::ensure_network(pool, &concurrent),
        database::ensure_network(pool, &concurrent),
    );
    first.expect("first concurrent startup succeeds");
    second.expect("second concurrent startup succeeds");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM networks WHERE slug = $1")
        .bind(&concurrent.slug)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "concurrent startups must share one identity");

    sqlx::query("DELETE FROM networks WHERE slug IN ($1, $2)")
        .bind(&network.slug)
        .bind(&concurrent.slug)
        .execute(pool)
        .await
        .expect("remove unreferenced bootstrap fixtures");
}

#[tokio::test]
async fn m1_schema_enforces_publication_boundaries() {
    let Some(database_url) = test_database_url() else {
        eprintln!("skipping M1 schema integration test: TEST_DATABASE_URL is unset");
        return;
    };

    let pool = PgPool::connect(&database_url)
        .await
        .expect("connect test database");
    reset_database(&pool).await;
    network_bootstrap_preserves_identity(&pool).await;

    let publisher_id = Uuid::new_v4();
    let namespace_id = Uuid::new_v4();
    let package_id = Uuid::new_v4();
    let network_id = Uuid::new_v4();
    let release_id = Uuid::new_v4();

    let mut transaction = pool.begin().await.expect("begin seed transaction");
    sqlx::query("INSERT INTO publishers (id, display_name) VALUES ($1, $2)")
        .bind(publisher_id)
        .bind("Example Publisher")
        .execute(&mut *transaction)
        .await
        .expect("insert publisher");
    sqlx::query("INSERT INTO namespaces (id, normalized_name, title) VALUES ($1, $2, $3)")
        .bind(namespace_id)
        .bind("ckb_idl")
        .bind("CKB IDL")
        .execute(&mut *transaction)
        .await
        .expect("insert namespace");
    sqlx::query(
        "INSERT INTO namespace_memberships (namespace_id, publisher_id, role) VALUES ($1, $2, 'owner')",
    )
    .bind(namespace_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert owner membership");
    sqlx::query(
        "INSERT INTO packages (id, namespace_id, normalized_name, title) VALUES ($1, $2, $3, $4)",
    )
    .bind(package_id)
    .bind(namespace_id)
    .bind("simple_lock")
    .bind("Simple Lock")
    .execute(&mut *transaction)
    .await
    .expect("insert package");
    sqlx::query(
        "INSERT INTO networks (id, slug, display_name, genesis_hash) VALUES ($1, $2, $3, $4)",
    )
    .bind(network_id)
    .bind("ckb_testnet")
    .bind("CKB Testnet")
    .bind(vec![0x33_u8; 32])
    .execute(&mut *transaction)
    .await
    .expect("insert network");
    let executable_hash = vec![0x66_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, 2, 'application/octet-stream', $2, 'executable', 'none')",
    )
    .bind(&executable_hash)
    .bind(artifact_storage_key(&executable_hash))
    .execute(&mut *transaction)
    .await
    .expect("insert executable artifact");
    sqlx::query(
        "INSERT INTO releases (id, package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, $3, $4)",
    )
    .bind(release_id)
    .bind(package_id)
    .bind(publisher_id)
    .bind("0.1.0")
    .execute(&mut *transaction)
    .await
    .expect("insert release");
    sqlx::query(
        "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'executable', 'simple_lock')",
    )
    .bind(release_id)
    .bind(&executable_hash)
    .execute(&mut *transaction)
    .await
    .expect("attach executable artifact");
    sqlx::query(
        "INSERT INTO deployment_references (release_id, network_id, transaction_hash, output_index, declared_hash_type, declared_code_hash) VALUES ($1, $2, $3, $4, 'data', $5)",
    )
    .bind(release_id)
    .bind(network_id)
    .bind(vec![0x11_u8; 32])
    .bind(0_i64)
    .bind(vec![0x22_u8; 32])
    .execute(&mut *transaction)
    .await
    .expect("insert deployment reference");
    transaction.commit().await.expect("commit no-IDL release");

    let idl_artifact_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM release_artifacts WHERE release_id = $1 AND role = 'idl'",
    )
    .bind(release_id)
    .fetch_one(&pool)
    .await
    .expect("count IDL artifacts");
    assert_eq!(idl_artifact_count, 0, "releases without IDL are valid");

    require_namespace_permission(
        &pool,
        publisher_id,
        namespace_id,
        NamespacePermission::Publish,
    )
    .await
    .expect("namespace owner may publish");
    require_namespace_permission(
        &pool,
        publisher_id,
        namespace_id,
        NamespacePermission::ManageMembers,
    )
    .await
    .expect("namespace owner may manage memberships");
    assert!(
        require_namespace_permission(
            &pool,
            Uuid::new_v4(),
            namespace_id,
            NamespacePermission::Publish,
        )
        .await
        .is_err(),
        "publishers without namespace membership are denied"
    );

    let github_account = upsert_github_publisher(
        &pool,
        GitHubIdentity::new(
            "123456",
            "octocat",
            Some("https://avatars.githubusercontent.com/u/123456".to_string()),
        )
        .expect("valid GitHub identity"),
    )
    .await
    .expect("create publisher from GitHub identity");
    assert_eq!(github_account.status, PublisherStatus::Active);
    let refreshed_github_account = upsert_github_publisher(
        &pool,
        GitHubIdentity::new(
            "123456",
            "octocat-renamed",
            Some("https://avatars.githubusercontent.com/u/123456?v=2".to_string()),
        )
        .expect("valid refreshed GitHub identity"),
    )
    .await
    .expect("refresh publisher from the same GitHub identity");
    assert_eq!(
        refreshed_github_account.publisher_id,
        github_account.publisher_id
    );
    let refreshed_login: String = sqlx::query_scalar(
        "SELECT provider_login FROM publisher_identities WHERE provider = 'github' AND provider_subject = '123456'",
    )
    .fetch_one(&pool)
    .await
    .expect("read refreshed GitHub login");
    assert_eq!(refreshed_login, "octocat-renamed");

    if let Some(redis_url) = test_redis_url() {
        let redis_client = redis::Client::open(redis_url).expect("open test Redis client");
        let redis = redis_client
            .get_connection_manager()
            .await
            .expect("connect test Redis");
        let mut oauth_redis = redis.clone();
        let pending_authorization = PendingAuthorization::new(
            "/api-docs/".to_string(),
            "initiating-browser-nonce".to_string(),
        );
        store_pending_authorization(&mut oauth_redis, &pending_authorization)
            .await
            .expect("store pending OAuth authorization");
        assert!(
            take_pending_authorization(
                &mut oauth_redis,
                &pending_authorization.state,
                "different-browser-nonce",
            )
            .await
            .expect("check mismatched browser nonce")
            .is_none(),
            "a callback from another browser must not consume OAuth state"
        );
        assert!(
            take_pending_authorization(
                &mut oauth_redis,
                &pending_authorization.state,
                &pending_authorization.browser_nonce,
            )
            .await
            .expect("consume matching browser nonce")
            .is_some(),
            "the initiating browser may consume OAuth state"
        );
        assert!(
            take_pending_authorization(
                &mut oauth_redis,
                &pending_authorization.state,
                &pending_authorization.browser_nonce,
            )
            .await
            .expect("check replayed OAuth state")
            .is_none(),
            "OAuth state is one-time use"
        );
        let auth_storage_root =
            std::env::temp_dir().join(format!("registry-auth-{}", Uuid::new_v4()));
        fs::create_dir_all(&auth_storage_root).expect("create auth storage root");
        let auth_storage = Arc::new(
            LocalFileSystem::new_with_prefix(&auth_storage_root).expect("create auth storage"),
        );
        let auth_state = AppState::new(test_config(), pool.clone(), redis, auth_storage);

        let unauthenticated = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/auth/me")
                    .body(Body::empty())
                    .expect("build unauthenticated request"),
            )
            .await
            .expect("serve unauthenticated request");
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let invalid_session = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/auth/me")
                    .header("cookie", "registry_session=not-a-session")
                    .body(Body::empty())
                    .expect("build invalid-session request"),
            )
            .await
            .expect("serve invalid-session request");
        assert_eq!(invalid_session.status(), StatusCode::UNAUTHORIZED);

        let mut redis = auth_state.redis.clone();
        let active_session = create_session(&mut redis, github_account.publisher_id)
            .await
            .expect("create active session");
        let authenticated = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/auth/me")
                    .header("cookie", format!("registry_session={active_session}"))
                    .body(Body::empty())
                    .expect("build authenticated request"),
            )
            .await
            .expect("serve authenticated request");
        assert_eq!(authenticated.status(), StatusCode::OK);

        let owner_session = create_session(&mut redis, publisher_id)
            .await
            .expect("create owner session");
        let created_namespace = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(
                        json!({ "name": "publish_test", "title": "Publish Test" }).to_string(),
                    ))
                    .expect("build namespace request"),
            )
            .await
            .expect("serve namespace request");
        assert_eq!(created_namespace.status(), StatusCode::CREATED);

        let created_package = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(
                        json!({ "name": "simple_lock", "title": "Simple Lock" }).to_string(),
                    ))
                    .expect("build package request"),
            )
            .await
            .expect("serve package request");
        assert_eq!(created_package.status(), StatusCode::CREATED);

        let executable_bytes = b"publication executable";
        let executable_sha256 = format!("0x{}", hex::encode(Sha256::digest(executable_bytes)));
        let uploaded_executable = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/artifacts")
                    .header("content-type", "application/octet-stream")
                    .header("x-artifact-kind", "executable")
                    .header("x-artifact-sha256", &executable_sha256)
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(executable_bytes.to_vec()))
                    .expect("build executable upload"),
            )
            .await
            .expect("serve executable upload");
        assert_eq!(uploaded_executable.status(), StatusCode::CREATED);

        let uploaded_bytes = b"publication endpoint artifact";
        let uploaded_sha256 = format!("0x{}", hex::encode(Sha256::digest(uploaded_bytes)));
        let uploaded_artifact = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/artifacts")
                    .header("content-type", "application/octet-stream")
                    .header("x-artifact-kind", "other")
                    .header("x-artifact-sha256", &uploaded_sha256)
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(uploaded_bytes.to_vec()))
                    .expect("build artifact request"),
            )
            .await
            .expect("serve artifact request");
        assert_eq!(uploaded_artifact.status(), StatusCode::CREATED);

        let release_body = json!({
            "version": "1.0.0",
            "metadata": {},
            "deployments": [{
                "network": "ckb_testnet",
                "transaction_hash": format!("0x{}", "11".repeat(32)),
                "output_index": 0,
                "hash_type": "data",
                "code_hash": format!("0x{}", "22".repeat(32))
            }],
            "artifacts": [{
                "sha256": executable_sha256,
                "role": "executable",
                "filename": "simple_lock"
            }, {
                "sha256": uploaded_sha256,
                "role": "other",
                "filename": "artifact.bin"
            }]
        });
        let published_release = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(release_body.to_string()))
                    .expect("build release request"),
            )
            .await
            .expect("serve release request");
        assert_eq!(published_release.status(), StatusCode::CREATED);
        let initial_deployment_id: Uuid = sqlx::query_scalar(
            "SELECT deployment_references.id FROM deployment_references \
             INNER JOIN releases ON releases.id = deployment_references.release_id \
             INNER JOIN packages ON packages.id = releases.package_id \
             INNER JOIN namespaces ON namespaces.id = packages.namespace_id \
             WHERE namespaces.normalized_name = 'publish_test' \
               AND packages.normalized_name = 'simple_lock' \
               AND releases.normalized_version = '1.0.0'",
        )
        .fetch_one(&pool)
        .await
        .expect("find initial deployment");
        let initial_release_id: Uuid =
            sqlx::query_scalar("SELECT release_id FROM deployment_references WHERE id = $1")
                .bind(initial_deployment_id)
                .fetch_one(&pool)
                .await
                .expect("find initial release");
        for claim_type in [
            "deployment_inclusion",
            "deployment_identity",
            "deployment_liveness",
        ] {
            sqlx::query(
                "INSERT INTO verification_claims \
                 (release_id, deployment_reference_id, claim_type, status, issuer, evidence) \
                 VALUES ($1, $2, $3::verification_claim_type, 'verified', 'registry', $4)",
            )
            .bind(initial_release_id)
            .bind(initial_deployment_id)
            .bind(claim_type)
            .bind(json!({
                "checked_at_unix_secs": chrono::Utc::now().timestamp() as u64
            }))
            .execute(&pool)
            .await
            .expect("insert initial verification claim");
        }
        let initial_job_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verification_jobs WHERE deployment_reference_id = $1",
        )
        .bind(initial_deployment_id)
        .fetch_one(&pool)
        .await
        .expect("count initial verification jobs");
        assert_eq!(initial_job_count, 1, "publication schedules one job");

        let no_deployment_release = json!({
            "version": "1.0.2",
            "metadata": {},
            "artifacts": [{
                "sha256": executable_sha256,
                "role": "executable",
                "filename": "simple_lock"
            }]
        });
        let no_deployment_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(no_deployment_release.to_string()))
                    .expect("build no-deployment release request"),
            )
            .await
            .expect("serve no-deployment release request");
        assert_eq!(no_deployment_response.status(), StatusCode::CREATED);
        let no_deployment_id: Uuid = sqlx::query_scalar(
            "SELECT releases.id FROM releases \
             INNER JOIN packages ON packages.id = releases.package_id \
             INNER JOIN namespaces ON namespaces.id = packages.namespace_id \
             WHERE namespaces.normalized_name = 'publish_test' \
               AND packages.normalized_name = 'simple_lock' \
               AND releases.normalized_version = '1.0.2'",
        )
        .fetch_one(&pool)
        .await
        .expect("find no-deployment release");
        let no_deployment_job_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verification_jobs jobs INNER JOIN deployment_references deployments ON deployments.id = jobs.deployment_reference_id WHERE deployments.release_id = $1",
        )
        .bind(no_deployment_id)
        .fetch_one(&pool)
        .await
        .expect("count no-deployment jobs");
        assert_eq!(
            no_deployment_job_count, 0,
            "undeployed release schedules no job"
        );

        let deployment_registration = json!({
            "executable_sha256": executable_sha256,
            "network": "ckb_testnet",
            "transaction_hash": format!("0x{}", "66".repeat(32)),
            "output_index": 0,
            "hash_type": "data",
            "code_hash": format!("0x{}", "77".repeat(32))
        });
        let registered_deployment = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.2/deployments")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(deployment_registration.to_string()))
                    .expect("build deployment registration"),
            )
            .await
            .expect("serve deployment registration");
        assert_eq!(registered_deployment.status(), StatusCode::CREATED);
        let registered_body: serde_json::Value = serde_json::from_slice(
            &to_bytes(registered_deployment.into_body(), usize::MAX)
                .await
                .expect("read registered deployment"),
        )
        .expect("decode registered deployment");
        let registered_id = registered_body["id"].clone();

        let replayed_deployment = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.2/deployments")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(deployment_registration.to_string()))
                    .expect("build replayed deployment registration"),
            )
            .await
            .expect("serve replayed deployment registration");
        assert_eq!(replayed_deployment.status(), StatusCode::OK);
        let replayed_body: serde_json::Value = serde_json::from_slice(
            &to_bytes(replayed_deployment.into_body(), usize::MAX)
                .await
                .expect("read replayed deployment"),
        )
        .expect("decode replayed deployment");
        assert_eq!(replayed_body["id"], registered_id);

        let conflicting_registration = json!({
            "executable_sha256": executable_sha256,
            "network": "ckb_testnet",
            "transaction_hash": format!("0x{}", "66".repeat(32)),
            "output_index": 0,
            "hash_type": "data",
            "code_hash": format!("0x{}", "88".repeat(32))
        });
        let conflicting_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.2/deployments")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(conflicting_registration.to_string()))
                    .expect("build conflicting deployment registration"),
            )
            .await
            .expect("serve conflicting deployment registration");
        assert_eq!(conflicting_response.status(), StatusCode::CONFLICT);

        let community_release = json!({
            "version": "1.0.4",
            "metadata": {},
            "artifacts": [{
                "sha256": executable_sha256,
                "role": "executable",
                "filename": "simple_lock"
            }]
        });
        let community_release_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(community_release.to_string()))
                    .expect("build community release request"),
            )
            .await
            .expect("serve community release request");
        assert_eq!(community_release_response.status(), StatusCode::CREATED);
        let community_registration = json!({
            "executable_sha256": executable_sha256,
            "network": "ckb_testnet",
            "transaction_hash": format!("0x{}", "99".repeat(32)),
            "output_index": 0,
            "hash_type": "data",
            "code_hash": format!("0x{}", "aa".repeat(32))
        });
        let community_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.4/deployments")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={active_session}"))
                    .body(Body::from(community_registration.to_string()))
                    .expect("build community deployment registration"),
            )
            .await
            .expect("serve community deployment registration");
        assert_eq!(community_response.status(), StatusCode::CREATED);
        let community_body: serde_json::Value = serde_json::from_slice(
            &to_bytes(community_response.into_body(), usize::MAX)
                .await
                .expect("read community registration"),
        )
        .expect("decode community registration");
        assert_eq!(community_body["registration_kind"], "community");
        assert_eq!(
            community_body["registered_by_publisher_id"],
            github_account.publisher_id.to_string()
        );
        let community_deployment_id = Uuid::parse_str(community_body["id"].as_str().unwrap())
            .expect("parse community deployment id");
        let queued_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM verification_jobs")
            .fetch_one(&pool)
            .await
            .expect("count queued verification jobs");
        assert_eq!(queued_jobs, 3, "each registered deployment has one job");

        let first_lease = claim_next(&pool, "test-worker-1", Duration::from_secs(1))
            .await
            .expect("claim first verification job")
            .expect("a queued job exists");
        sqlx::query("UPDATE verification_jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1")
            .bind(first_lease.job.id)
            .execute(&pool)
            .await
            .expect("expire first worker lease");
        let recovered_lease = claim_next(&pool, "test-worker-2", Duration::from_secs(30))
            .await
            .expect("recover expired verification job")
            .expect("expired job is claimable");
        assert_eq!(recovered_lease.job.id, first_lease.job.id);
        assert_eq!(
            recovered_lease.attempt_number,
            first_lease.attempt_number + 1
        );
        assert!(matches!(
            complete(&pool, &first_lease, JobOutcome::Succeeded).await,
            Err(script_registry_server::error::AppError::Conflict(_))
        ));
        complete(
            &pool,
            &recovered_lease,
            JobOutcome::Retry {
                available_at: chrono::Utc::now() - chrono::Duration::seconds(1),
                code: "test_retry".to_string(),
                message: "test transient failure".to_string(),
            },
        )
        .await
        .expect("complete recovered job for retry");
        let exhausted_lease = claim_next(&pool, "test-worker-3", Duration::from_secs(30))
            .await
            .expect("claim retried verification job")
            .expect("retried job is claimable");
        complete(
            &pool,
            &exhausted_lease,
            JobOutcome::DeadLetter {
                code: "test_exhausted".to_string(),
                message: "test dead-letter transition".to_string(),
            },
        )
        .await
        .expect("complete retried job as dead letter");
        let dead_letter_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verification_jobs WHERE id = $1 AND state = 'dead_letter'",
        )
        .bind(exhausted_lease.job.id)
        .fetch_one(&pool)
        .await
        .expect("count dead-letter job");
        assert_eq!(dead_letter_count, 1);
        let attempt_states: Vec<String> = sqlx::query_scalar(
            "SELECT state::text FROM verification_job_attempts WHERE job_id = $1 ORDER BY attempt_number",
        )
        .bind(exhausted_lease.job.id)
        .fetch_all(&pool)
        .await
        .expect("read verification attempt history");
        assert_eq!(attempt_states, vec!["failed", "retry_wait", "dead_letter"]);

        let unauthorized_requeue = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/verification/jobs/{}/requeue",
                        exhausted_lease.job.id
                    ))
                    .header("cookie", format!("registry_session={active_session}"))
                    .body(Body::empty())
                    .expect("build unauthorized requeue request"),
            )
            .await
            .expect("serve unauthorized requeue request");
        assert_eq!(unauthorized_requeue.status(), StatusCode::FORBIDDEN);

        let requeue_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/verification/jobs/{}/requeue",
                        exhausted_lease.job.id
                    ))
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::empty())
                    .expect("build authorized requeue request"),
            )
            .await
            .expect("serve authorized requeue request");
        assert_eq!(requeue_response.status(), StatusCode::NO_CONTENT);
        let requeued_state: (String, i32) = sqlx::query_as(
            "SELECT state::text, failed_attempts FROM verification_jobs WHERE id = $1",
        )
        .bind(exhausted_lease.job.id)
        .fetch_one(&pool)
        .await
        .expect("read requeued verification job");
        assert_eq!(requeued_state, ("queued".to_string(), 0));
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_events WHERE action = 'verification_job_requeued' AND subject_ref = $1",
        )
        .bind(exhausted_lease.job.id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count requeue audit event");
        assert_eq!(audit_count, 1);
        // Keep this retry fixture out of the later worker pass. claim_next
        // orders by availability, so an immediately requeued job would update
        // the earlier public verification claims with the mock pending result.
        sqlx::query(
            "UPDATE verification_jobs SET available_at = now() + interval '1 hour' WHERE id = $1",
        )
        .bind(exhausted_lease.job.id)
        .execute(&pool)
        .await
        .expect("isolate requeued job from worker pass");

        let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock CKB RPC");
        let rpc_address = rpc_listener.local_addr().expect("read mock RPC address");
        let rpc_server = tokio::spawn(async move {
            axum::serve(
                rpc_listener,
                Router::new().route("/", post(pending_ckb_rpc)),
            )
            .await
            .expect("serve mock CKB RPC");
        });
        let worker_network = CkbNetworkConfig {
            slug: "ckb_testnet".to_string(),
            display_name: "CKB Testnet".to_string(),
            genesis_hash: [0x33; 32],
            rpc_urls: vec![reqwest::Url::parse(&format!("http://{rpc_address}/")).unwrap()],
            request_timeout: Duration::from_secs(2),
            max_concurrency: 1,
            poll_interval: Duration::from_secs(1),
            required_confirmations: 1,
            reorg_recheck_depth: 1,
            max_retry_attempts: 3,
        };
        let worker_rpc =
            Arc::new(CkbRpcClient::new(&worker_network).expect("create mock RPC client"));
        let worker_artifacts = Arc::new(ArtifactService::new(
            auth_state.storage.clone(),
            pool.clone(),
            Default::default(),
        ));
        let worker = VerificationWorker::new(
            pool.clone(),
            worker_artifacts,
            worker_rpc,
            worker_network,
            "integration-worker".to_string(),
            Duration::from_secs(30),
            1,
        )
        .expect("create integration worker");
        worker
            .run_once()
            .await
            .expect("process pending worker jobs");
        let pending_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verification_jobs WHERE state = 'queued' AND attempt_count > 0",
        )
        .fetch_one(&pool)
        .await
        .expect("count pending worker jobs");
        assert!(
            pending_jobs > 0,
            "pending RPC observations must be requeued"
        );

        let community_release_id: Uuid =
            sqlx::query_scalar("SELECT release_id FROM deployment_references WHERE id = $1")
                .bind(community_deployment_id)
                .fetch_one(&pool)
                .await
                .expect("find community release for freshness fixture");
        for claim_type in [
            "deployment_inclusion",
            "deployment_identity",
            "deployment_liveness",
        ] {
            sqlx::query(
                "INSERT INTO verification_claims \
                 (release_id, deployment_reference_id, claim_type, status, issuer, evidence, observed_at, expires_at) \
                 VALUES ($1, $2, $3::verification_claim_type, 'verified', 'registry', $4, now() - interval '2 hours', now() - interval '1 second')",
            )
            .bind(community_release_id)
            .bind(community_deployment_id)
            .bind(claim_type)
            .bind(json!({"checked_at_unix_secs": 1}))
            .execute(&pool)
            .await
            .expect("seed expired verification evidence");
        }
        sqlx::query(
            "UPDATE verification_jobs SET state = 'succeeded', completed_at = now(), worker_id = NULL, lease_token = NULL, lease_expires_at = NULL WHERE deployment_reference_id = $1",
        )
        .bind(community_deployment_id)
        .execute(&pool)
        .await
        .expect("mark initial verification job successful");
        let revalidation_count = schedule_stale_revalidations(&pool, "ckb_testnet")
            .await
            .expect("schedule stale verification");
        assert_eq!(revalidation_count, 1);
        let revalidated_state: String = sqlx::query_scalar(
            "SELECT state::text FROM verification_jobs WHERE deployment_reference_id = $1",
        )
        .bind(community_deployment_id)
        .fetch_one(&pool)
        .await
        .expect("read revalidated job state");
        assert_eq!(revalidated_state, "queued");
        rpc_server.abort();

        let missing_executable_release = json!({
            "version": "1.0.3",
            "metadata": {},
            "artifacts": [{
                "sha256": uploaded_sha256,
                "role": "other",
                "filename": "artifact.bin"
            }]
        });
        let missing_executable_response = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(missing_executable_release.to_string()))
                    .expect("build missing-executable release request"),
            )
            .await
            .expect("serve missing-executable release request");
        assert_eq!(
            missing_executable_response.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );

        let public_release = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.0")
                    .body(Body::empty())
                    .expect("build public release request"),
            )
            .await
            .expect("serve public release request");
        assert_eq!(public_release.status(), StatusCode::OK);
        let public_release_body = to_bytes(public_release.into_body(), usize::MAX)
            .await
            .expect("read public release body");
        let public_release: serde_json::Value =
            serde_json::from_slice(&public_release_body).expect("decode public release");
        assert!(public_release["idl_sha256"].is_null());
        assert_eq!(
            public_release["deployments"][0]["verification"]["idl_binding"],
            "not_applicable"
        );
        assert_eq!(public_release["deployment_registration"], "registered");
        assert_eq!(
            public_release["deployments"][0]["verification"]["status"],
            "verified"
        );
        assert_eq!(
            public_release["deployments"][0]["verification"]["freshness"],
            "fresh"
        );

        let previous_claims: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT claim_type::text, id FROM verification_claims WHERE deployment_reference_id = $1 AND issuer = 'registry' ORDER BY claim_type",
        )
        .bind(community_deployment_id)
        .fetch_all(&pool)
        .await
        .expect("read claims for reorg supersession");
        sqlx::query(
            "UPDATE verification_jobs SET available_at = now() + interval '1 hour' WHERE deployment_reference_id <> $1 AND state IN ('queued', 'retry_wait')",
        )
        .bind(community_deployment_id)
        .execute(&pool)
        .await
        .expect("isolate reorg revalidation job");
        let reorg_lease = claim_next(&pool, "reorg-test-worker", Duration::from_secs(30))
            .await
            .expect("claim stale revalidation job")
            .expect("stale revalidation job is queued");
        let reorg_evidence = DeploymentEvidence {
            schema_version: 1,
            network: "ckb_testnet".into(),
            network_genesis_hash: Hash32([0; 32]),
            transaction_hash: Hash32([0x11; 32]),
            output_index: 0,
            executable_artifact_sha256: Hash32([0x22; 32]),
            state: ObservationState::Reorged,
            observed_block: Some(BlockObservation {
                hash: Hash32([0x33; 32]),
                number: 100,
            }),
            observed_tip: Some(BlockObservation {
                hash: Hash32([0x44; 32]),
                number: 110,
            }),
            confirmation_count: 11,
            required_confirmations: NonZeroU64::new(1).unwrap(),
            observed_code_hash: Some(Hash32([0x55; 32])),
            observed_hash_type: Some(HashType::Data),
            cell_status: Some(CellStatus::Live),
            spent_by_transaction_hash: None,
            observed_at_unix_secs: 2,
            checked_at_unix_secs: 3,
            rpc_endpoint_identifier: "testnet-test".into(),
            worker_version: "test".into(),
            failure: Some(VerificationFailure {
                code: "noncanonical_inclusion".into(),
                message: "the previous inclusion block was replaced".into(),
            }),
        };
        complete_with_evidence_and_supersession(
            &pool,
            &reorg_lease,
            &reorg_evidence,
            JobOutcome::Retry {
                available_at: chrono::Utc::now(),
                code: "reorg_recheck".into(),
                message: "recheck after reorganization".into(),
            },
            &previous_claims,
        )
        .await
        .expect("persist reorg supersession");
        let superseded_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verification_claims WHERE deployment_reference_id = $1 AND supersedes_claim_id IS NOT NULL",
        )
        .bind(community_deployment_id)
        .fetch_one(&pool)
        .await
        .expect("count superseded claims");
        assert_eq!(superseded_count, 3);

        let public_artifact = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri(format!("/artifacts/{uploaded_sha256}"))
                    .body(Body::empty())
                    .expect("build public artifact request"),
            )
            .await
            .expect("serve public artifact request");
        assert_eq!(public_artifact.status(), StatusCode::OK);

        let public_content = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri(format!("/artifacts/{uploaded_sha256}/content"))
                    .body(Body::empty())
                    .expect("build public content request"),
            )
            .await
            .expect("serve public content request");
        assert_eq!(public_content.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(public_content.into_body(), usize::MAX)
                .await
                .expect("read public artifact content"),
            uploaded_bytes.as_slice()
        );

        let canonical_idl = br#"{"idl_version":"0.1.0","interfaces":[{"encoding":{"id":"ckb-idl-linear-0.1.0"},"fields":[{"name":"preimage","required":true,"type":"bytes"}],"id":"lock_witness","kind":"witness_args.lock"}]}"#;
        let idl_sha256 = format!("0x{}", hex::encode(Sha256::digest(canonical_idl)));
        let idl_upload = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/artifacts")
                    .header("content-type", "application/vnd.ckb-idl+json")
                    .header("x-artifact-kind", "idl")
                    .header("x-artifact-sha256", &idl_sha256)
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(canonical_idl.to_vec()))
                    .expect("build IDL upload"),
            )
            .await
            .expect("serve IDL upload");
        assert_eq!(idl_upload.status(), StatusCode::CREATED);
        let idl_release = json!({"version":"1.0.1","metadata":{},"deployments":[{"network":"ckb_testnet","transaction_hash":format!("0x{}", "44".repeat(32)),"output_index":0,"hash_type":"data","code_hash":format!("0x{}", "55".repeat(32))}],"artifacts":[{"sha256":executable_sha256,"role":"executable","filename":"simple_lock"},{"sha256":idl_sha256,"role":"idl","filename":"idl.json"}]});
        let idl_published = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(idl_release.to_string()))
                    .expect("build IDL release"),
            )
            .await
            .expect("serve IDL release");
        assert_eq!(idl_published.status(), StatusCode::CREATED);
        let idl_read = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.1")
                    .body(Body::empty())
                    .expect("build IDL read"),
            )
            .await
            .expect("serve IDL read");
        let idl_read: serde_json::Value = serde_json::from_slice(
            &to_bytes(idl_read.into_body(), usize::MAX)
                .await
                .expect("read IDL release"),
        )
        .expect("decode IDL release");
        assert_eq!(idl_read["idl_sha256"], idl_sha256);
        assert_eq!(
            idl_read["deployments"][0]["verification"]["idl_binding"],
            "pending"
        );

        let bound_bytes = integration_bound_executable();
        let bound_sha256 = format!("0x{}", hex::encode(Sha256::digest(&bound_bytes)));
        let bound_upload = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/artifacts")
                    .header("content-type", EXECUTABLE_MEDIA_TYPE)
                    .header("x-artifact-kind", "executable")
                    .header("x-artifact-sha256", &bound_sha256)
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(bound_bytes.clone()))
                    .expect("build bound executable upload"),
            )
            .await
            .expect("serve bound executable upload");
        assert_eq!(bound_upload.status(), StatusCode::CREATED);
        let bound_tx_hash = format!("0x{}", "66".repeat(32));
        let bound_code_hash = format!("0x{}", hex::encode(ckb_data_hash(&bound_bytes)));
        let bound_release = json!({
            "version": "1.0.5",
            "metadata": {},
            "deployments": [{
                "network": "ckb_testnet",
                "transaction_hash": bound_tx_hash,
                "output_index": 0,
                "hash_type": "data",
                "code_hash": bound_code_hash
            }],
            "artifacts": [
                {"sha256": bound_sha256, "role": "executable", "filename": "bound_lock"},
                {"sha256": idl_sha256, "role": "idl", "filename": "idl.json"}
            ]
        });
        let bound_published = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(bound_release.to_string()))
                    .expect("build bound release"),
            )
            .await
            .expect("serve bound release");
        assert_eq!(bound_published.status(), StatusCode::CREATED);
        let bound_deployment_id: Uuid = sqlx::query_scalar(
            "SELECT deployment_references.id FROM deployment_references \
             INNER JOIN releases ON releases.id = deployment_references.release_id \
             WHERE releases.normalized_version = '1.0.5'",
        )
        .fetch_one(&pool)
        .await
        .expect("find bound deployment");
        sqlx::query(
            "UPDATE verification_jobs SET available_at = now() + interval '1 hour' \
             WHERE deployment_reference_id <> $1",
        )
        .bind(bound_deployment_id)
        .execute(&pool)
        .await
        .expect("isolate bound verification job");

        let bound_rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind bound mock CKB RPC");
        let bound_rpc_address = bound_rpc_listener
            .local_addr()
            .expect("read bound mock RPC address");
        let bound_rpc_server = tokio::spawn(async move {
            axum::serve(
                bound_rpc_listener,
                Router::new().route("/", post(bound_ckb_rpc)),
            )
            .await
            .expect("serve bound mock CKB RPC");
        });
        let bound_network = CkbNetworkConfig {
            slug: "ckb_testnet".to_string(),
            display_name: "CKB Testnet".to_string(),
            genesis_hash: [0x33; 32],
            rpc_urls: vec![reqwest::Url::parse(&format!("http://{bound_rpc_address}/")).unwrap()],
            request_timeout: Duration::from_secs(2),
            max_concurrency: 1,
            poll_interval: Duration::from_secs(1),
            required_confirmations: 1,
            reorg_recheck_depth: 1,
            max_retry_attempts: 3,
        };
        let bound_worker = VerificationWorker::new(
            pool.clone(),
            Arc::new(ArtifactService::new(
                auth_state.storage.clone(),
                pool.clone(),
                Default::default(),
            )),
            Arc::new(CkbRpcClient::new(&bound_network).expect("create bound RPC client")),
            bound_network,
            "bound-integration-worker".to_string(),
            Duration::from_secs(30),
            1,
        )
        .expect("create bound integration worker");
        bound_worker
            .run_once()
            .await
            .expect("verify bound deployment");
        let binding_status: String = sqlx::query_scalar(
            "SELECT status::text FROM verification_claims \
             WHERE deployment_reference_id = $1 AND claim_type = 'idl_binding'::verification_claim_type \
             ORDER BY recorded_at DESC LIMIT 1",
        )
        .bind(bound_deployment_id)
        .fetch_one(&pool)
        .await
        .expect("read IDL binding claim");
        assert_eq!(binding_status, "verified");
        let bound_read = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.5")
                    .body(Body::empty())
                    .expect("build bound release read"),
            )
            .await
            .expect("serve bound release read");
        let bound_read: Value = serde_json::from_slice(
            &to_bytes(bound_read.into_body(), usize::MAX)
                .await
                .expect("read bound release"),
        )
        .expect("decode bound release");
        assert_eq!(
            bound_read["deployments"][0]["verification"]["idl_binding"],
            "verified"
        );
        bound_rpc_server.abort();

        let attestation = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.1/interface-attestation")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(json!({"idl_sha256": idl_sha256}).to_string()))
                    .expect("build legacy attestation"),
            )
            .await
            .expect("serve legacy attestation");
        assert_eq!(attestation.status(), StatusCode::CREATED);
        let attested_read = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces/publish_test/packages/simple_lock/releases/1.0.1")
                    .body(Body::empty())
                    .expect("build attested release read"),
            )
            .await
            .expect("serve attested release read");
        let attested_read: Value = serde_json::from_slice(
            &to_bytes(attested_read.into_body(), usize::MAX)
                .await
                .expect("read attested release"),
        )
        .expect("decode attested release");
        assert_eq!(
            attested_read["legacy_interface_attestation"],
            "publisher_attested"
        );

        let first = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces/publish_test/packages/simple_lock/releases?limit=1")
                    .body(Body::empty())
                    .expect("build first page"),
            )
            .await
            .expect("serve first page");
        let first: serde_json::Value = serde_json::from_slice(
            &to_bytes(first.into_body(), usize::MAX)
                .await
                .expect("read first page"),
        )
        .expect("decode first page");
        let cursor = first["page"]["next_cursor"].as_str().expect("next cursor");
        let second = build_app(auth_state.clone()).expect("build app").oneshot(Request::builder().uri(format!("/namespaces/publish_test/packages/simple_lock/releases?limit=1&cursor={cursor}")).body(Body::empty()).expect("build second page")).await.expect("serve second page");
        let second: serde_json::Value = serde_json::from_slice(
            &to_bytes(second.into_body(), usize::MAX)
                .await
                .expect("read second page"),
        )
        .expect("decode second page");
        assert_ne!(first["items"][0]["id"], second["items"][0]["id"]);
        let second_cursor = second["page"]["next_cursor"]
            .as_str()
            .expect("second page cursor");
        let third = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/namespaces/publish_test/packages/simple_lock/releases?limit=1&cursor={second_cursor}"
                    ))
                    .body(Body::empty())
                    .expect("build third page"),
            )
            .await
            .expect("serve third page");
        let third: serde_json::Value = serde_json::from_slice(
            &to_bytes(third.into_body(), usize::MAX)
                .await
                .expect("read third page"),
        )
        .expect("decode third page");
        assert_ne!(second["items"][0]["id"], third["items"][0]["id"]);
        let third_cursor = third["page"]["next_cursor"]
            .as_str()
            .expect("third page cursor");
        let fourth = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/namespaces/publish_test/packages/simple_lock/releases?limit=1&cursor={third_cursor}"
                    ))
                    .body(Body::empty())
                    .expect("build fourth page"),
            )
            .await
            .expect("serve fourth page");
        let fourth: serde_json::Value = serde_json::from_slice(
            &to_bytes(fourth.into_body(), usize::MAX)
                .await
                .expect("read fourth page"),
        )
        .expect("decode fourth page");
        assert_ne!(third["items"][0]["id"], fourth["items"][0]["id"]);
        let fourth_cursor = fourth["page"]["next_cursor"]
            .as_str()
            .expect("fourth page cursor for the added bound release");
        let fifth = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/namespaces/publish_test/packages/simple_lock/releases?limit=1&cursor={fourth_cursor}"
                    ))
                    .body(Body::empty())
                    .expect("build fifth page"),
            )
            .await
            .expect("serve fifth page");
        let fifth: serde_json::Value = serde_json::from_slice(
            &to_bytes(fifth.into_body(), usize::MAX)
                .await
                .expect("read fifth page"),
        )
        .expect("decode fifth page");
        assert_ne!(fourth["items"][0]["id"], fifth["items"][0]["id"]);
        assert!(fifth["page"]["next_cursor"].is_null());
        let bad_limit = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces?limit=0")
                    .body(Body::empty())
                    .expect("build bad limit"),
            )
            .await
            .expect("serve bad limit");
        assert_eq!(bad_limit.status(), StatusCode::BAD_REQUEST);
        let bad_cursor = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/namespaces?cursor=invalid")
                    .body(Body::empty())
                    .expect("build bad cursor"),
            )
            .await
            .expect("serve bad cursor");
        assert_eq!(bad_cursor.status(), StatusCode::BAD_REQUEST);

        let duplicate_release = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages/simple_lock/releases")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={owner_session}"))
                    .body(Body::from(release_body.to_string()))
                    .expect("build duplicate release request"),
            )
            .await
            .expect("serve duplicate release request");
        assert_eq!(duplicate_release.status(), StatusCode::CONFLICT);

        let non_member_session = create_session(&mut redis, github_account.publisher_id)
            .await
            .expect("create non-member session");
        let denied_package = build_app(auth_state.clone())
            .expect("build app")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/namespaces/publish_test/packages")
                    .header("content-type", "application/json")
                    .header("cookie", format!("registry_session={non_member_session}"))
                    .body(Body::from(
                        json!({ "name": "denied", "title": "Denied" }).to_string(),
                    ))
                    .expect("build non-member package request"),
            )
            .await
            .expect("serve non-member package request");
        assert_eq!(denied_package.status(), StatusCode::FORBIDDEN);

        vellum::check_profiles(
            auth_state.clone(),
            publisher_id,
            github_account.publisher_id,
        )
        .await;

        sqlx::query("UPDATE publishers SET status = 'disabled' WHERE id = $1")
            .bind(github_account.publisher_id)
            .execute(&pool)
            .await
            .expect("disable publisher");
        let disabled = build_app(auth_state)
            .expect("build app")
            .oneshot(
                Request::builder()
                    .uri("/auth/me")
                    .header("cookie", format!("registry_session={active_session}"))
                    .body(Body::empty())
                    .expect("build disabled-publisher request"),
            )
            .await
            .expect("serve disabled-publisher request");
        assert_eq!(disabled.status(), StatusCode::FORBIDDEN);

        fs::remove_dir_all(auth_storage_root).expect("remove auth storage root");
    } else {
        eprintln!("skipping auth session integration assertions: TEST_REDIS_URL is unset");
    }

    sqlx::query("UPDATE networks SET display_name = 'CKB Testnet renamed' WHERE id = $1")
        .bind(network_id)
        .execute(&pool)
        .await
        .expect("network display names remain editable");
    assert!(
        sqlx::query("UPDATE networks SET genesis_hash = $1 WHERE id = $2")
            .bind(vec![0x34_u8; 32])
            .bind(network_id)
            .execute(&pool)
            .await
            .is_err(),
        "network genesis hashes must be immutable"
    );

    let duplicate_version = sqlx::query(
            "INSERT INTO releases (package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, '0.1.0')",
        )
        .bind(package_id)
        .bind(publisher_id)
        .execute(&pool)
        .await
        .expect_err("duplicate package version must fail");
    assert_database_error(
        duplicate_version,
        "23505",
        "releases_package_id_normalized_version_key",
    );

    let invalid_identifier = sqlx::query(
        "INSERT INTO namespaces (normalized_name, title) VALUES ('not-valid', 'Invalid')",
    )
    .execute(&pool)
    .await
    .expect_err("hyphenated namespace must fail");
    assert_database_error(
        invalid_identifier,
        "23514",
        "namespaces_normalized_name_check",
    );
    assert!(
        sqlx::query(
            "INSERT INTO packages (namespace_id, normalized_name, title) VALUES ($1, 'orphan', 'Orphan')",
        )
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .is_err(),
        "package namespace must exist"
    );

    let mut transaction = pool.begin().await.expect("begin no-owner transaction");
    sqlx::query(
        "INSERT INTO namespaces (id, normalized_name, title) VALUES ($1, 'no_owner', 'No Owner')",
    )
    .bind(Uuid::new_v4())
    .execute(&mut *transaction)
    .await
    .expect("insert no-owner namespace");
    assert!(
        transaction.commit().await.is_err(),
        "a namespace without exactly one owner must fail at commit"
    );

    let second_publisher_id = Uuid::new_v4();
    let second_namespace_id = Uuid::new_v4();
    let mut transaction = pool.begin().await.expect("begin owner-move transaction");
    sqlx::query("INSERT INTO publishers (id, display_name) VALUES ($1, 'Second Publisher')")
        .bind(second_publisher_id)
        .execute(&mut *transaction)
        .await
        .expect("insert second publisher");
    sqlx::query(
        "INSERT INTO namespaces (id, normalized_name, title) VALUES ($1, 'second', 'Second')",
    )
    .bind(second_namespace_id)
    .execute(&mut *transaction)
    .await
    .expect("insert second namespace");
    sqlx::query(
        "INSERT INTO namespace_memberships (namespace_id, publisher_id, role) VALUES ($1, $2, 'owner')",
    )
    .bind(second_namespace_id)
    .bind(second_publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert second owner");
    sqlx::query(
        "UPDATE namespace_memberships SET namespace_id = $1, role = 'publisher' WHERE namespace_id = $2 AND publisher_id = $3",
    )
    .bind(second_namespace_id)
    .bind(namespace_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("move existing owner membership");
    assert!(
        transaction.commit().await.is_err(),
        "moving an owner must still preserve an owner for the old namespace"
    );

    let no_deployment_artifact = vec![0x67_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, 2, 'application/octet-stream', $2, 'executable', 'none')",
    )
    .bind(&no_deployment_artifact)
    .bind(artifact_storage_key(&no_deployment_artifact))
    .execute(&pool)
    .await
    .expect("insert no-deployment executable artifact");
    let no_deployment_release_id = Uuid::new_v4();
    let mut transaction = pool.begin().await.expect("begin no-deployment transaction");
    sqlx::query(
        "INSERT INTO releases (id, package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, $3, '0.2.0')",
    )
    .bind(no_deployment_release_id)
    .bind(package_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert release without deployment");
    sqlx::query(
        "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'executable', 'legacy_lock')",
    )
    .bind(no_deployment_release_id)
    .bind(&no_deployment_artifact)
    .execute(&mut *transaction)
    .await
    .expect("attach no-deployment executable");
    transaction
        .commit()
        .await
        .expect("release without deployment is valid when executable exists");
    let persisted_release: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM releases WHERE package_id = $1 AND normalized_version = '0.2.0'",
    )
    .bind(package_id)
    .fetch_one(&pool)
    .await
    .expect("check no-deployment release");
    assert_eq!(persisted_release, 1, "release without deployment persists");

    let missing_release_id = Uuid::new_v4();
    let mut transaction = pool
        .begin()
        .await
        .expect("begin missing-executable transaction");
    sqlx::query(
        "INSERT INTO releases (id, package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, $3, '0.3.0')",
    )
    .bind(missing_release_id)
    .bind(package_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert release missing executable");
    assert!(
        transaction.commit().await.is_err(),
        "a release without an executable must fail at commit"
    );

    let second_executable_hash = vec![0x68_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, 2, 'application/octet-stream', $2, 'executable', 'none')",
    )
    .bind(&second_executable_hash)
    .bind(artifact_storage_key(&second_executable_hash))
    .execute(&pool)
    .await
    .expect("insert second executable artifact");
    let multiple_release_id = Uuid::new_v4();
    let mut transaction = pool
        .begin()
        .await
        .expect("begin multiple-executable transaction");
    sqlx::query(
        "INSERT INTO releases (id, package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, $3, '0.4.0')",
    )
    .bind(multiple_release_id)
    .bind(package_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert release with multiple executables");
    for (hash, filename) in [
        (&executable_hash, "first"),
        (&second_executable_hash, "second"),
    ] {
        sqlx::query(
            "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'executable', $3)",
        )
        .bind(multiple_release_id)
        .bind(hash)
        .bind(filename)
        .execute(&mut *transaction)
        .await
        .expect("attach executable artifact");
    }
    assert!(
        transaction.commit().await.is_err(),
        "a release with multiple executables must fail at commit"
    );

    let executable_artifact_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM release_artifacts WHERE release_id = $1 AND role = 'executable'",
    )
    .bind(release_id)
    .fetch_one(&pool)
    .await
    .expect("find primary executable attachment");
    let cross_release_deployment = sqlx::query(
        "INSERT INTO deployment_references (release_id, network_id, transaction_hash, output_index, declared_hash_type, declared_code_hash, executable_artifact_id) VALUES ($1, $2, $3, 99, 'data', $4, $5)",
    )
    .bind(no_deployment_release_id)
    .bind(network_id)
    .bind(vec![0x12_u8; 32])
    .bind(vec![0x13_u8; 32])
    .bind(executable_artifact_id)
    .execute(&pool)
    .await
    .expect_err("deployment cannot reference another release's executable");
    let Error::Database(cross_release_error) = cross_release_deployment else {
        panic!("expected a database error for cross-release executable");
    };
    assert_eq!(cross_release_error.code().as_deref(), Some("23514"));

    let artifact_hash = vec![0x44_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key) VALUES ($1, 2, 'application/octet-stream', $2)",
    )
    .bind(&artifact_hash)
    .bind(artifact_storage_key(&artifact_hash))
    .execute(&pool)
    .await
    .expect("insert artifact");
    let artifact_metadata: (String, String) = sqlx::query_as(
        "SELECT kind::text, canonicalization::text FROM artifacts WHERE sha256 = $1",
    )
    .bind(&artifact_hash)
    .fetch_one(&pool)
    .await
    .expect("read default artifact metadata");
    assert_eq!(artifact_metadata, ("other".to_string(), "none".to_string()));
    assert!(
        sqlx::query("UPDATE artifacts SET byte_length = 3 WHERE sha256 = $1")
            .bind(artifact_hash.clone())
            .execute(&pool)
            .await
            .is_err(),
        "artifacts must be immutable"
    );
    assert!(
        sqlx::query("UPDATE releases SET summary = 'changed' WHERE id = $1")
            .bind(release_id)
            .execute(&pool)
            .await
            .is_err(),
        "releases must be immutable"
    );
    assert!(
        sqlx::query("UPDATE namespaces SET normalized_name = 'renamed' WHERE id = $1")
            .bind(namespace_id)
            .execute(&pool)
            .await
            .is_err(),
        "namespace identities must be immutable"
    );
    assert!(
        sqlx::query("UPDATE packages SET normalized_name = 'renamed' WHERE id = $1")
            .bind(package_id)
            .execute(&pool)
            .await
            .is_err(),
        "package coordinates must be immutable"
    );

    let disposable_publisher_id: Uuid = sqlx::query_scalar(
        "INSERT INTO publishers (display_name) VALUES ('Disposable Publisher') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("insert disposable publisher");
    assert!(
        sqlx::query("DELETE FROM publishers WHERE id = $1")
            .bind(disposable_publisher_id)
            .execute(&pool)
            .await
            .is_err(),
        "publishers must be disabled rather than deleted"
    );

    let disposable_package_id: Uuid = sqlx::query_scalar(
        "INSERT INTO packages (namespace_id, normalized_name, title) VALUES ($1, 'disposable', 'Disposable') RETURNING id",
    )
    .bind(namespace_id)
    .fetch_one(&pool)
    .await
    .expect("insert disposable package");
    assert!(
        sqlx::query("DELETE FROM packages WHERE id = $1")
            .bind(disposable_package_id)
            .execute(&pool)
            .await
            .is_err(),
        "packages must be archived rather than deleted"
    );

    let deployment_reference_id: Uuid =
        sqlx::query_scalar("SELECT id FROM deployment_references WHERE release_id = $1")
            .bind(release_id)
            .fetch_one(&pool)
            .await
            .expect("find deployment reference");
    assert!(
        sqlx::query("UPDATE deployment_references SET output_index = 1 WHERE id = $1")
            .bind(deployment_reference_id)
            .execute(&pool)
            .await
            .is_err(),
        "deployment references must be immutable"
    );

    let idl_hash = vec![0x55_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, 2, 'application/vnd.ckb-idl+json', $2, 'idl', 'rfc8785')",
    )
    .bind(&idl_hash)
    .bind(artifact_storage_key(&idl_hash))
    .execute(&pool)
    .await
    .expect("insert IDL artifact");
    let invalid_artifact_metadata = sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, 2, 'application/vnd.ckb-idl+json', $2, 'idl', 'none')",
    )
    .bind(vec![0x66_u8; 32])
    .bind(artifact_storage_key(&[0x66_u8; 32]))
    .execute(&pool)
    .await
    .expect_err("IDL artifacts must use RFC 8785 canonicalization");
    assert_database_error(
        invalid_artifact_metadata,
        "23514",
        "artifacts_canonicalization_matches_kind",
    );
    let idl_attachment_with_other_artifact = sqlx::query(
        "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'idl', 'not-idl.json')",
    )
    .bind(release_id)
    .bind(&artifact_hash)
    .execute(&pool)
    .await;
    assert!(
        idl_attachment_with_other_artifact.is_err(),
        "IDL attachments must reference validated IDL artifacts"
    );
    let missing_idl_attachment = sqlx::query(
        "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'idl', 'missing-idl.json')",
    )
    .bind(release_id)
    .bind(vec![0x77_u8; 32])
    .execute(&pool)
    .await
    .expect_err("IDL attachments must reject an artifact not visible to the role check");
    let Error::Database(database_error) = missing_idl_attachment else {
        panic!("expected a database error for a missing IDL artifact");
    };
    assert_eq!(database_error.code().as_deref(), Some("23514"));
    let idl_attachment_id: Uuid = sqlx::query_scalar(
        "INSERT INTO release_artifacts (release_id, artifact_sha256, role, filename) VALUES ($1, $2, 'idl', 'idl.json') RETURNING id",
    )
    .bind(release_id)
    .bind(idl_hash)
    .fetch_one(&pool)
    .await
    .expect("attach IDL artifact");
    assert!(
        sqlx::query("DELETE FROM release_artifacts WHERE id = $1")
            .bind(idl_attachment_id)
            .execute(&pool)
            .await
            .is_err(),
        "release-artifact attachments must be immutable"
    );

    let claim_id: Uuid = sqlx::query_scalar(
        "INSERT INTO verification_claims (release_id, interface_artifact_id, claim_type, status, issuer, issuer_publisher_id) VALUES ($1, $2, 'legacy_interface_attestation', 'verified', 'publisher', $3) RETURNING id",
    )
    .bind(release_id)
    .bind(idl_attachment_id)
    .bind(publisher_id)
    .fetch_one(&pool)
    .await
    .expect("insert legacy interface attestation");
    assert!(
        sqlx::query("UPDATE verification_claims SET status = 'failed' WHERE id = $1")
            .bind(claim_id)
            .execute(&pool)
            .await
            .is_err(),
        "verification claims must be immutable"
    );
    assert!(
        sqlx::query(
            "INSERT INTO verification_claims (release_id, deployment_reference_id, claim_type, status, issuer, issuer_publisher_id) VALUES ($1, $2, 'deployment_identity', 'verified', 'publisher', $3)",
        )
        .bind(release_id)
        .bind(deployment_reference_id)
        .bind(publisher_id)
        .execute(&pool)
        .await
        .is_err(),
        "deployment verification claims must be registry-issued"
    );

    let audit_event_id: Uuid = sqlx::query_scalar(
        "INSERT INTO audit_events (action, subject_type, subject_ref) VALUES ('package_created', 'package', $1) RETURNING id",
    )
    .bind(package_id.to_string())
    .fetch_one(&pool)
    .await
    .expect("insert audit event");
    assert!(
        sqlx::query("DELETE FROM audit_events WHERE id = $1")
            .bind(audit_event_id)
            .execute(&pool)
            .await
            .is_err(),
        "audit events must be append-only"
    );

    let storage_root = std::env::temp_dir().join(format!("registry-artifacts-{}", Uuid::new_v4()));
    fs::create_dir_all(&storage_root).expect("create artifact storage root");
    let storage = Arc::new(LocalFileSystem::new_with_prefix(&storage_root).expect("local store"));
    let service = ArtifactService::new(storage.clone(), pool.clone(), ArtifactLimits::default());
    let bytes = b"content-addressed artifact".to_vec();

    let conflicting_bytes = b"validated artifact bytes".to_vec();
    let conflicting_sha256: [u8; 32] = Sha256::digest(&conflicting_bytes).into();
    storage
        .put(
            &artifact_path(&conflicting_sha256),
            b"xxxxxxxxxxxxxxxxxxxxxxxx".to_vec().into(),
        )
        .await
        .expect("seed conflicting object");
    assert!(matches!(
        service
            .persist(ArtifactInput {
                kind: ArtifactKind::Other,
                media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
                expected_sha256: Some(conflicting_sha256),
                bytes: conflicting_bytes,
            })
            .await,
        Err(ArtifactError::StoredBytesConflict { .. })
    ));
    let conflicting_row_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE sha256 = $1")
            .bind(conflicting_sha256.to_vec())
            .fetch_one(&pool)
            .await
            .expect("count conflicting artifact rows");
    assert_eq!(
        conflicting_row_count, 0,
        "conflicting stored bytes must not create artifact metadata"
    );

    let release_artifact_count_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM release_artifacts")
            .fetch_one(&pool)
            .await
            .expect("count release artifacts before standalone persistence");

    let first = service
        .persist(ArtifactInput {
            kind: ArtifactKind::Other,
            media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
            expected_sha256: None,
            bytes: bytes.clone(),
        })
        .await
        .expect("store artifact");
    let duplicate = service
        .persist(ArtifactInput {
            kind: ArtifactKind::Other,
            media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
            expected_sha256: Some(first.sha256),
            bytes: bytes.clone(),
        })
        .await
        .expect("idempotent duplicate");
    assert_eq!(first, duplicate);
    assert_eq!(
        get_exact(storage.as_ref(), &first.sha256, first.byte_length)
            .await
            .expect("read stored artifact"),
        bytes
    );
    let retrieved = service
        .retrieve(first.sha256)
        .await
        .expect("retrieve exact stored artifact");
    assert_eq!(retrieved.record, first);
    assert_eq!(retrieved.bytes, bytes);
    assert!(matches!(
        service.retrieve([0_u8; 32]).await,
        Err(ArtifactError::NotFound { .. })
    ));
    let release_artifact_count_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM release_artifacts")
            .fetch_one(&pool)
            .await
            .expect("count release artifacts after standalone persistence");
    assert_eq!(
        release_artifact_count_after, release_artifact_count_before,
        "artifact storage must not attach artifacts to releases"
    );

    assert!(matches!(
        service
            .persist(ArtifactInput {
                kind: ArtifactKind::Executable,
                media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
                expected_sha256: Some(first.sha256),
                bytes,
            })
            .await,
        Err(ArtifactError::MetadataConflict { .. })
    ));

    let missing_bytes = b"database row without an object".to_vec();
    let missing_sha256: [u8; 32] = Sha256::digest(&missing_bytes).into();
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key, kind, canonicalization) VALUES ($1, $2, 'application/octet-stream', $3, 'other', 'none')",
    )
    .bind(missing_sha256.to_vec())
    .bind(i64::try_from(missing_bytes.len()).expect("test length fits i64"))
    .bind(artifact_storage_key(&missing_sha256))
    .execute(&pool)
    .await
    .expect("insert row with deliberately missing object");
    assert!(matches!(
        service
            .persist(ArtifactInput {
                kind: ArtifactKind::Other,
                media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
                expected_sha256: Some(missing_sha256),
                bytes: missing_bytes,
            })
            .await,
        Err(ArtifactError::Storage(
            ArtifactStorageError::NotFound { .. }
        ))
    ));
    assert!(matches!(
        service.retrieve(missing_sha256).await,
        Err(ArtifactError::StorageCorruption { .. })
    ));

    let failed_root =
        std::env::temp_dir().join(format!("registry-artifacts-fail-{}", Uuid::new_v4()));
    fs::create_dir_all(&failed_root).expect("create failing storage root");
    let failed_storage =
        Arc::new(LocalFileSystem::new_with_prefix(&failed_root).expect("failing local store"));
    fs::remove_dir_all(&failed_root).expect("remove failing storage root");
    fs::write(&failed_root, b"not a directory").expect("replace failing storage root with file");
    let failing_service =
        ArtifactService::new(failed_storage, pool.clone(), ArtifactLimits::default());
    let failed_bytes = b"storage write failure".to_vec();
    let failed_sha256: [u8; 32] = Sha256::digest(&failed_bytes).into();
    assert!(matches!(
        failing_service
            .persist(ArtifactInput {
                kind: ArtifactKind::Other,
                media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
                expected_sha256: Some(failed_sha256),
                bytes: failed_bytes,
            })
            .await,
        Err(ArtifactError::Storage(ArtifactStorageError::Backend { .. }))
    ));
    let failed_row_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE sha256 = $1")
            .bind(failed_sha256.to_vec())
            .fetch_one(&pool)
            .await
            .expect("count failed storage artifact rows");
    assert_eq!(
        failed_row_count, 0,
        "failed storage writes must not create database rows"
    );
    fs::remove_file(&failed_root).expect("remove failing storage marker");

    let database_failure_bytes = b"database insert failure after object write".to_vec();
    let database_failure_sha256: [u8; 32] = Sha256::digest(&database_failure_bytes).into();
    let database_failure_hex = hex::encode(database_failure_sha256);
    sqlx::query(&format!(
        "ALTER TABLE artifacts ADD CONSTRAINT artifacts_test_reject_digest CHECK (encode(sha256, 'hex') <> '{database_failure_hex}')"
    ))
    .execute(&pool)
    .await
    .expect("install database failure constraint");
    assert!(matches!(
        service
            .persist(ArtifactInput {
                kind: ArtifactKind::Other,
                media_type: EXECUTABLE_MEDIA_TYPE.to_owned(),
                expected_sha256: Some(database_failure_sha256),
                bytes: database_failure_bytes.clone(),
            })
            .await,
        Err(ArtifactError::Database(_))
    ));
    assert_eq!(
        get_exact(
            storage.as_ref(),
            &database_failure_sha256,
            u64::try_from(database_failure_bytes.len()).expect("test length fits u64"),
        )
        .await
        .expect("orphaned object remains available for reconciliation"),
        database_failure_bytes
    );
    let database_failure_row_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM artifacts WHERE sha256 = $1")
            .bind(database_failure_sha256.to_vec())
            .fetch_one(&pool)
            .await
            .expect("count database-failed artifact rows");
    assert_eq!(
        database_failure_row_count, 0,
        "database insertion failures must not leave dangling references"
    );
    sqlx::query("ALTER TABLE artifacts DROP CONSTRAINT artifacts_test_reject_digest")
        .execute(&pool)
        .await
        .expect("remove database failure constraint");

    fs::remove_dir_all(storage_root).expect("remove artifact storage root");
}
