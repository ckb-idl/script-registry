use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Request, StatusCode},
    routing::get,
};
use script_registry_server::{
    app::build_app, auth::session::create_session, state::AppState, vellum::VellumEndpoint,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tower::ServiceExt;
use uuid::Uuid;

const SETTINGS: &str = "/auth/me/vellum";
const OWNER: &str = "did:ckb:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FIRST: &str = "did:ckb:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CHOSEN: &str = "did:ckb:cccccccccccccccccccccccccccccccc";

fn lookup(account: &str, dids: &[&str]) -> Value {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let matches: Vec<_> = dids.iter().map(|did| {
        json!({"did": did, "reputation": 160, "verifiedAt": now - 1, "claimId": "unused"})
    }).collect();
    json!({"ok": true, "version": "1", "network": "ckb_testnet", "platform": "github",
        "accountId": account, "policyVersion": "vellum.reputation.v9", "evaluatedAt": now,
        "matches": matches})
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    session: &str,
    body: Value,
    expected: u16,
) -> Value {
    let mut builder = Request::builder().method(method).uri(path);
    if !session.is_empty() {
        builder = builder.header("cookie", format!("registry_session={session}"));
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected, "{method} {path}");
    if path.ends_with("/vellum") {
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    if !matches!(expected, 200 | 201) {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap()
}

#[cfg(feature = "vellum-issuer")]
#[path = "issuer.rs"]
mod issuer;

fn client(state: &AppState) -> Router {
    let peer = SocketAddr::from((*Uuid::new_v4().as_bytes(), 8080));
    build_app(state.clone())
        .unwrap()
        .layer(axum::Extension(ConnectInfo(peer)))
}

async fn publish(app: &Router, session: &str, version: &str, tag: u8, expected: u16) -> Value {
    let executable = b"vellum test executable";
    let executable_sha256 = format!("0x{}", hex::encode(Sha256::digest(executable)));
    let uploaded = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/namespaces/ckb_idl/artifacts")
                .header("content-type", "application/octet-stream")
                .header("x-artifact-kind", "executable")
                .header("cookie", format!("registry_session={session}"))
                .body(Body::from(executable.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        uploaded.status(),
        StatusCode::CREATED,
        "POST executable artifact"
    );
    request(
        app,
        "POST",
        "/namespaces/ckb_idl/packages/simple_lock/releases",
        session,
        json!({"version":version,"metadata":{},"artifacts":[{
            "sha256": executable_sha256, "role":"executable", "filename":"simple_lock"
        }],"deployments":[{
            "network":"ckb_testnet","transaction_hash": format!("0x{}",hex::encode([tag;32])),
            "output_index":0,"hash_type":"data","code_hash":format!("0x{}", "64".repeat(32))
        }]}),
        expected,
    )
    .await
}

async fn check_stale_consent(state: &AppState, session: &str) {
    let current = client(state);
    let mut delayed = state.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let gate = (started.clone(), resume.clone());
    let stub = Router::new().route(
        "/api/resolve/github/123456",
        get(move || async move {
            gate.0.notify_one();
            gate.1.notified().await;
            Json(lookup("123456", &[CHOSEN]))
        }),
    );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    delayed.vellum = VellumEndpoint::Loopback(socket.local_addr().unwrap().port());
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let slow = client(&delayed);
    let display = json!({"did": CHOSEN, "issue_publication_claims": false});

    // Repeat the original visible state while an older opt-in waits for the resolver.
    for actions in [&["DELETE"][..], &["DELETE", "PUT"], &["PUT"]] {
        let stale = request(
            &slow,
            "PUT",
            SETTINGS,
            session,
            json!({"did": CHOSEN, "issue_publication_claims": true}),
            409,
        );
        let update = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
                .await
                .unwrap();
            for method in actions {
                if *method == "DELETE" {
                    request(&current, "DELETE", SETTINGS, session, Value::Null, 204).await;
                } else {
                    request(&current, "PUT", SETTINGS, session, display.clone(), 200).await;
                }
            }
            resume.notify_one();
        };
        tokio::join!(stale, update);
        let settings = request(&current, "GET", SETTINGS, session, Value::Null, 200).await;
        assert_eq!(settings["issue_publication_claims"], false);
        if actions == ["DELETE"] {
            assert!(settings["selected_did"].is_null());
            request(&current, "PUT", SETTINGS, session, display.clone(), 200).await;
        } else {
            assert_eq!(settings["selected_did"], CHOSEN);
        }
    }
    server.abort();
}

pub async fn check_profiles(mut state: AppState, owner: Uuid, member: Uuid) {
    let responses = Arc::new(Mutex::new((
        StatusCode::OK,
        lookup("123456", &[FIRST, CHOSEN]),
    )));
    let member_response = responses.clone();
    let upstream = Router::new()
        .route(
            "/api/resolve/github/42",
            get(|| async { Json(lookup("42", &[OWNER])) }),
        )
        .route(
            "/api/resolve/github/123456",
            get(move |headers: HeaderMap| async move {
                assert!(!headers.contains_key("cookie") && !headers.contains_key("authorization"));
                let (status, value) = member_response.lock().unwrap().clone();
                (status, Json(value))
            }),
        );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    state.vellum = VellumEndpoint::Loopback(socket.local_addr().unwrap().port());
    let server = tokio::spawn(async move { axum::serve(socket, upstream).await.unwrap() });

    let db = &state.db;
    sqlx::query("INSERT INTO publisher_identities (publisher_id, provider, provider_subject, provider_login)
        VALUES ($1, 'github', '42', 'owner')")
        .bind(owner).execute(db).await.unwrap();
    sqlx::query(
        "INSERT INTO namespace_memberships (namespace_id, publisher_id, role)
        SELECT id, $1, 'publisher' FROM namespaces WHERE normalized_name = 'ckb_idl'",
    )
    .bind(member)
    .execute(db)
    .await
    .unwrap();
    let owner_session = create_session(&mut state.redis, owner).await.unwrap();
    let session = create_session(&mut state.redis, member).await.unwrap();
    let disabled = client(&state);
    let consent = json!({"did":CHOSEN,"issue_publication_claims":true});
    request(&disabled, "PUT", SETTINGS, &session, consent.clone(), 409).await;
    state.vellum_claims_enabled = true;
    let app = client(&state);
    responses.lock().unwrap().0 = StatusCode::SERVICE_UNAVAILABLE;
    let published = publish(&app, &session, "2.0.0", 0x63, 201).await;
    responses.lock().unwrap().0 = StatusCode::OK;
    let release = published["id"].as_str().unwrap();
    let public = format!("/publishers/{member}/vellum");
    let by_release = format!("/releases/{release}/publisher/vellum");
    let by_namespace = "/namespaces/ckb_idl/owner/vellum";
    let get = |path: &str, expected| {
        let path = path.to_owned();
        let app = &app;
        async move { request(app, "GET", &path, "", Value::Null, expected).await }
    };

    for method in ["GET", "PUT", "DELETE"] {
        request(&app, method, SETTINGS, "", json!({"did": CHOSEN}), 401).await;
    }
    let choices = request(&app, "GET", SETTINGS, &session, Value::Null, 200).await;
    assert!(choices["selected_did"].is_null());
    assert_eq!(choices["matches"].as_array().unwrap().len(), 2);
    get(&public, 404).await;
    get(by_namespace, 404).await;
    for body in [
        json!({"did": OWNER}),
        json!({"did": CHOSEN, "accountId": "42"}),
        json!({"did": "invalid"}),
    ] {
        request(&app, "PUT", SETTINGS, &session, body, 422).await;
    }
    request(
        &app,
        "PUT",
        SETTINGS,
        &owner_session,
        json!({"did": OWNER}),
        200,
    )
    .await;
    get(&by_release, 404).await;
    check_stale_consent(&state, &session).await;
    request(&app, "PUT", SETTINGS, &session, json!({"did": CHOSEN}), 200).await;
    let selected = request(&app, "GET", SETTINGS, &session, Value::Null, 200).await;
    assert_eq!(selected["selected_did"], CHOSEN);
    assert_eq!(get(by_namespace, 200).await["did"], OWNER);
    let profile = get(&by_release, 200).await;
    assert_eq!(profile["did"], CHOSEN);
    assert_eq!(profile["reputation"], 160);
    let fields = profile.as_object().unwrap();
    let public_keys = [
        "did",
        "profile_url",
        "reputation",
        "verified_at",
        "evaluated_at",
        "policy_version",
        "network",
    ];
    assert_eq!(fields.len(), public_keys.len());
    assert!(public_keys.iter().all(|key| fields.contains_key(*key)));

    assert_eq!(selected["publication_claims_available"], true);
    assert_eq!(selected["issue_publication_claims"], false);
    publish(&app, &session, "2.0.1", 0x65, 201).await;
    request(&app, "PUT", SETTINGS, &session, consent.clone(), 200).await;
    let settings = request(&app, "GET", SETTINGS, &session, Value::Null, 200).await;
    assert_eq!(settings["issue_publication_claims"], true);
    responses.lock().unwrap().0 = StatusCode::SERVICE_UNAVAILABLE;
    let issued = publish(&app, &session, "2.0.2", 0x66, 201).await;
    let id = Uuid::parse_str(issued["id"].as_str().unwrap()).unwrap();
    publish(&app, &session, "2.0.2", 0x67, 409).await;
    let mut tx = db.begin().await.unwrap();
    script_registry_server::vellum::issuance::enqueue(&mut tx, id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let receipts = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT release_id, subject_did, status FROM vellum_release_claims",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(receipts, vec![(id, CHOSEN.to_owned(), "queued".to_owned())]);
    #[cfg(feature = "vellum-issuer")]
    issuer::check_issuance(&state, &client(&state), &session, id, &responses).await;
    responses.lock().unwrap().0 = StatusCode::OK;
    let mut changed = lookup("123456", &[CHOSEN, FIRST]);
    changed["matches"][0]["reputation"] = json!(240);
    responses.lock().unwrap().1 = changed;
    assert_eq!(get(&public, 200).await["reputation"], 240);
    responses.lock().unwrap().1 = lookup("123456", &[FIRST]);
    get(&by_release, 404).await;
    responses.lock().unwrap().1 = lookup("42", &[CHOSEN]);
    get(&public, 502).await;
    let mut oversized = lookup("123456", &[CHOSEN]);
    oversized["padding"] = json!("x".repeat(150_000));
    responses.lock().unwrap().1 = oversized;
    get(&public, 502).await;
    responses.lock().unwrap().0 = StatusCode::SERVICE_UNAVAILABLE;
    get(&public, 503).await;
    get(&format!("/releases/{release}"), 200).await;
    request(&app, "PUT", SETTINGS, &session, json!({"did": FIRST}), 503).await;
    *responses.lock().unwrap() = (StatusCode::OK, lookup("123456", &[CHOSEN]));
    assert_eq!(get(&public, 200).await["did"], CHOSEN);

    sqlx::query("UPDATE publishers SET status = 'disabled' WHERE id = $1")
        .bind(member)
        .execute(db)
        .await
        .unwrap();
    get(&public, 404).await;
    request(&app, "GET", SETTINGS, &session, Value::Null, 403).await;
    sqlx::query("UPDATE publishers SET status = 'active' WHERE id = $1")
        .bind(member)
        .execute(db)
        .await
        .unwrap();

    request(&app, "DELETE", SETTINGS, &session, Value::Null, 401).await;
    let session = create_session(&mut state.redis, member).await.unwrap();
    sqlx::query("INSERT INTO publisher_identities (publisher_id, provider, provider_subject, provider_login)
        VALUES ($1, 'github', '777', 'another')")
        .bind(member).execute(db).await.unwrap();
    request(&app, "GET", SETTINGS, &session, Value::Null, 409).await;
    get(&public, 404).await;
    sqlx::query(
        "DELETE FROM publisher_identities WHERE publisher_id = $1 AND provider_subject = '777'",
    )
    .bind(member)
    .execute(db)
    .await
    .unwrap();
    assert_eq!(get(&public, 200).await["did"], CHOSEN);

    request(&app, "PUT", SETTINGS, &session, consent, 200).await;
    server.abort();
    request(&app, "DELETE", SETTINGS, &session, Value::Null, 204).await;
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM publisher_identities WHERE vellum_consent IS NOT NULL)"
        )
        .fetch_one(db)
        .await
        .unwrap()
    );
    get(&public, 404).await;
    get(&by_release, 404).await;
}
