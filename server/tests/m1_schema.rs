use std::env;

use script_registry_server::db::database;
use sqlx::{Error, PgPool};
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
}
