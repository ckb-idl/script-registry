use std::env;

use script_registry_server::db::database;
use sqlx::PgPool;
use uuid::Uuid;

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

async fn reset_database(pool: &PgPool) {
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

    assert!(
        sqlx::query(
            "INSERT INTO releases (package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, '0.1.0')",
        )
        .bind(package_id)
        .bind(publisher_id)
        .execute(&pool)
        .await
        .is_err(),
        "package versions must be unique"
    );
    assert!(
        sqlx::query(
            "INSERT INTO namespaces (normalized_name, title) VALUES ('not-valid', 'Invalid')"
        )
        .execute(&pool)
        .await
        .is_err(),
        "hyphens are not valid identifiers"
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

    let mut transaction = pool.begin().await.expect("begin no-deployment transaction");
    sqlx::query(
        "INSERT INTO releases (package_id, published_by_publisher_id, normalized_version) VALUES ($1, $2, '0.2.0')",
    )
    .bind(package_id)
    .bind(publisher_id)
    .execute(&mut *transaction)
    .await
    .expect("insert release without deployment");
    assert!(
        transaction.commit().await.is_err(),
        "a release without a deployment reference must fail at commit"
    );
    let rolled_back_release: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM releases WHERE package_id = $1 AND normalized_version = '0.2.0'",
    )
    .bind(package_id)
    .fetch_one(&pool)
    .await
    .expect("check rollback");
    assert_eq!(rolled_back_release, 0, "failed publication must roll back");

    let artifact_hash = vec![0x44_u8; 32];
    sqlx::query(
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key) VALUES ($1, 2, 'application/json', 'sha256/44')",
    )
    .bind(&artifact_hash)
    .execute(&pool)
    .await
    .expect("insert artifact");
    assert!(
        sqlx::query("UPDATE artifacts SET byte_length = 3 WHERE sha256 = $1")
            .bind(artifact_hash)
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
        "INSERT INTO artifacts (sha256, byte_length, media_type, storage_key) VALUES ($1, 2, 'application/json', 'sha256/55')",
    )
    .bind(&idl_hash)
    .execute(&pool)
    .await
    .expect("insert IDL artifact");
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
}
