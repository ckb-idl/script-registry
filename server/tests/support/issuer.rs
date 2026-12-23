use super::*;
use axum::routing::post;
use ckb_hash::blake2b_256;
use ckb_sdk::{ScriptGroup, unlock::generate_message};
use script_registry_server::vellum::issuer::Issuer;
use secp256k1::{
    Message, Secp256k1, SecretKey,
    ecdsa::{RecoverableSignature, RecoveryId},
};
use vellum_sdk::{
    Did, OutPoint, ScriptConfig, SignerConfig, Transaction,
    ckb_types::{
        packed::{OutPointVec, WitnessArgs},
        prelude::*,
    },
};

#[derive(Default)]
struct Node {
    submissions: Vec<Value>,
    status: &'static str,
    lose_response: bool,
    wrong_network: bool,
}

fn hex_value(bytes: impl AsRef<[u8]>) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn rpc(req: &Value, wallet: &SignerConfig, state: &mut Node) -> Value {
    let config = ScriptConfig::testnet();
    let lock = ckb_jsonrpc_types::Script::from(wallet.locks[0].clone());
    let arg = &req["params"][0];
    let result = match req["method"].as_str().unwrap() {
        "get_block_hash" => json!(hex_value(if state.wrong_network {
            [0; 32]
        } else {
            config.network.genesis_hash
        })),
        "get_live_cell" => {
            let group = OutPointVec::new_builder()
                .push(OutPoint::new([8; 32].into(), 0))
                .build();
            json!({"status":"live","cell":{"output":{"capacity":"0x174876e800","lock":lock,"type":null},
                "data":{"content":hex_value(group.as_slice()),"hash":hex_value(blake2b_256(group.as_slice()))}}})
        }
        "get_cells" => {
            let ty = if arg["script_type"] == "type" {
                arg["script"].clone()
            } else {
                Value::Null
            };
            let hash = hex_value(blake2b_256(ty.to_string()));
            json!({"objects":[{"out_point":{"tx_hash":hash,"index":"0x0"},
                "output":{"capacity":"0x174876e800","lock":lock,"type":ty},"output_data":"0x"}],"last_cursor":"0x01"})
        }
        "send_transaction" => {
            state.submissions.push(arg.clone());
            if std::mem::take(&mut state.lose_response) {
                return json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32603,"message":"response lost"}});
            }
            let tx: ckb_jsonrpc_types::Transaction = serde_json::from_value(arg.clone()).unwrap();
            json!(hex_value(Transaction::from(tx).calc_tx_hash().as_slice()))
        }
        "get_transaction" if !state.status.is_empty() => {
            let mut tx = state.submissions.last().unwrap().clone();
            tx["hash"] = arg.clone();
            json!({"transaction":tx,"tx_status":{"status":state.status}})
        }
        "get_transaction" => Value::Null,
        _ => panic!("unexpected RPC method"),
    };
    json!({"jsonrpc":"2.0","id":req["id"],"result":result})
}

async fn tick(worker: &Issuer, db: &sqlx::PgPool, id: Uuid, expected: &str) {
    sqlx::query("UPDATE vellum_release_claims SET retry_at=now() WHERE release_id=$1")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    assert!(worker.tick(db).await.unwrap());
    let status = sqlx::query_scalar::<_, String>(
        "SELECT status FROM vellum_release_claims WHERE release_id=$1",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(status, expected);
}

async fn assert_reserved(worker: &Issuer, db: &sqlx::PgPool, id: Uuid) {
    let reserved=sqlx::query_scalar::<_,bool>(
        "SELECT signed_tx IS NOT NULL AND tx_hash IS NOT NULL FROM vellum_release_claims WHERE release_id=$1",
    ).bind(id).fetch_one(db).await.unwrap();
    assert!(reserved);
    assert!(
        !worker.tick(db).await.unwrap(),
        "another release became eligible"
    );
}

async fn check_unsent_drafts(
    worker: &Issuer,
    db: &sqlx::PgPool,
    app: &Router,
    session: &str,
    node: &Mutex<Node>,
) -> Uuid {
    let before = node.lock().unwrap().submissions.len();
    let expired = publish(app, session, "2.0.4-alpha", 0x6d, 201).await;
    let expired = expired["id"].as_str().unwrap().parse().unwrap();
    tick(worker, db, expired, "prepared").await;

    let exhausted = publish(app, session, "2.0.4-beta", 0x6e, 201).await;
    let exhausted = exhausted["id"].as_str().unwrap().parse().unwrap();
    sqlx::query(
        "UPDATE vellum_release_claims SET prepared_at=now()-interval '25 hours' WHERE release_id=$1",
    )
    .bind(expired)
    .execute(db)
    .await
    .unwrap();
    tick(worker, db, expired, "failed").await;
    tick(worker, db, exhausted, "prepared").await;

    let next = publish(app, session, "2.0.4", 0x69, 201).await;
    let next = next["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE vellum_release_claims SET attempts=11 WHERE release_id=$1")
        .bind(exhausted)
        .execute(db)
        .await
        .unwrap();
    node.lock().unwrap().wrong_network = true;
    tick(worker, db, exhausted, "failed").await;
    node.lock().unwrap().wrong_network = false;
    tick(worker, db, next, "prepared").await;
    assert_eq!(node.lock().unwrap().submissions.len(), before);
    next
}

pub(super) async fn check_issuance(
    state: &AppState,
    app: &Router,
    session: &str,
    id: Uuid,
    responses: &Mutex<(StatusCode, Value)>,
) {
    let key = SecretKey::from_byte_array(&blake2b_256(Uuid::new_v4().as_bytes())).unwrap();
    let hash = blake2b_256(key.public_key(&Secp256k1::new()).serialize());
    let wallet = SignerConfig::testnet_secp256k1(hash[..20].try_into().unwrap());
    let payer = wallet.locks[0].clone();
    let node = Arc::new(Mutex::new(Node::default()));
    let rpc_state = node.clone();
    let stub = Router::new().route(
        "/",
        post(move |Json(body): Json<Value>| async move {
            Json(rpc(&body, &wallet, &mut rpc_state.lock().unwrap()))
        }),
    );
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let issuer = Did([0x11; 20]);
    let worker = Issuer::new(issuer, key, &url, state.vellum, 10).unwrap();
    let db = &state.db;
    let mut other = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('vellum_release_claims'))")
        .execute(&mut *other)
        .await
        .unwrap();
    assert!(!worker.tick(db).await.unwrap());
    other.rollback().await.unwrap();
    tick(&worker, db, id, "queued").await;
    responses.lock().unwrap().0 = StatusCode::OK;
    node.lock().unwrap().wrong_network = true;
    tick(&worker, db, id, "queued").await;
    node.lock().unwrap().wrong_network = false;
    tick(&worker, db, id, "prepared").await;
    tick(&worker, db, id, "submitting").await;
    assert!(node.lock().unwrap().submissions.is_empty());
    node.lock().unwrap().lose_response = true;
    tick(&worker, db, id, "submitting").await;
    let restarted = Issuer::new(issuer, key, &url, state.vellum, 10).unwrap();
    tick(&restarted, db, id, "submitted").await;
    {
        let node = node.lock().unwrap();
        assert_eq!(node.submissions.len(), 2);
        assert!(node.submissions[0] == node.submissions[1]);
        let tx: ckb_jsonrpc_types::Transaction =
            serde_json::from_value(node.submissions[0].clone()).unwrap();
        let tx = Transaction::from(tx);
        let witness = WitnessArgs::from_slice(&tx.witnesses().get(0).unwrap().raw_data()).unwrap();
        let signature = witness.lock().to_opt().unwrap().raw_data();
        assert_eq!(signature.len(), 65);
        let mut group = ScriptGroup::from_lock_script(&payer);
        group.input_indices = vec![0];
        let message =
            generate_message(&tx.clone().into_view(), &group, vec![0; 65].into()).unwrap();
        let signature = RecoverableSignature::from_compact(
            &signature[..64],
            RecoveryId::try_from(i32::from(signature[64])).unwrap(),
        )
        .unwrap();
        let secp = Secp256k1::new();
        let message = Message::from_digest(message.as_ref().try_into().unwrap());
        assert_eq!(
            secp.recover_ecdsa(&message, &signature).unwrap(),
            key.public_key(&secp)
        );
        assert_eq!(tx.raw().outputs().get(1).unwrap().lock(), payer);
        let cfg = ScriptConfig::testnet();
        let output = tx.raw().outputs().get(0).unwrap();
        let claim = cfg
            .scripts
            .decode_claim_cell(&output, &tx.raw().outputs_data().get(0).unwrap().raw_data())
            .unwrap();
        assert_eq!(
            output.lock(),
            cfg.scripts
                .subject_lock(cfg.did_lock.unwrap(), CHOSEN.parse().unwrap())
        );
        assert_eq!(claim.claim.issuer, issuer);
        assert_eq!(
            hex::encode(claim.schema_hash),
            "e6e38631218d79e597682399125f7205bdb5957ce7af211afd8c53884eac8789"
        );
        let payload = serde_json::to_value(claim.claim.payload).unwrap();
        assert_eq!(payload["release_id"], id.to_string());
        assert_eq!(payload["namespace"], "ckb_idl");
        assert_eq!(payload["package"], "simple_lock");
        assert_eq!(payload["version"], "2.0.2");
        assert_eq!(payload.as_object().unwrap().len(), 5);
    }
    node.lock().unwrap().status = "pending";
    tick(&worker, db, id, "submitted").await;
    let stale = publish(app, session, "2.0.3", 0x68, 201).await;
    sqlx::query("UPDATE vellum_release_claims SET prepared_at=now()-interval '25 hours' WHERE release_id=$1")
        .bind(id).execute(db).await.unwrap();
    for status in ["pending", "proposed", ""] {
        node.lock().unwrap().status = status;
        tick(&restarted, db, id, "reconciling").await;
        assert_reserved(&worker, db, id).await;
        assert_eq!(node.lock().unwrap().submissions.len(), 2);
    }
    node.lock().unwrap().status = "committed";
    tick(&worker, db, id, "committed").await;
    responses.lock().unwrap().1 = lookup("123456", &[FIRST]);
    tick(
        &worker,
        db,
        stale["id"].as_str().unwrap().parse().unwrap(),
        "cancelled",
    )
    .await;
    responses.lock().unwrap().1 = lookup("123456", &[FIRST, CHOSEN]);
    node.lock().unwrap().status = "";
    let revoked = check_unsent_drafts(&worker, db, app, session, &node).await;
    request(app, "DELETE", SETTINGS, session, Value::Null, 204).await;
    request(
        app,
        "PUT",
        SETTINGS,
        session,
        json!({"did":CHOSEN,"issue_publication_claims":true}),
        200,
    )
    .await;
    tick(&worker, db, revoked, "cancelled").await;
    assert_eq!(node.lock().unwrap().submissions.len(), 2);
    let failed = publish(app, session, "2.0.5", 0x6a, 201).await;
    let failed = failed["id"].as_str().unwrap().parse().unwrap();
    tick(&worker, db, failed, "prepared").await;
    let rotated = Issuer::new(Did([0x22; 20]), key, &url, state.vellum, 10).unwrap();
    tick(&worker, db, failed, "submitting").await;
    tick(&rotated, db, failed, "submitting").await;
    assert_eq!(node.lock().unwrap().submissions.len(), 2);
    tick(&worker, db, failed, "submitted").await;
    let next = publish(app, session, "2.0.6", 0x6b, 201).await;
    let next = next["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE vellum_release_claims SET attempts=11 WHERE release_id=$1")
        .bind(failed)
        .execute(db)
        .await
        .unwrap();
    node.lock().unwrap().wrong_network = true;
    tick(&worker, db, failed, "reconciling").await;
    assert_reserved(&restarted, db, failed).await;
    node.lock().unwrap().wrong_network = false;
    tick(&restarted, db, failed, "reconciling").await;
    assert_reserved(&worker, db, failed).await;
    assert_eq!(node.lock().unwrap().submissions.len(), 3);
    node.lock().unwrap().status = "rejected";
    tick(&worker, db, failed, "failed").await;
    let limited = Issuer::new(issuer, key, &url, state.vellum, 1).unwrap();
    assert!(!limited.tick(db).await.unwrap());
    node.lock().unwrap().status = "";
    tick(&worker, db, next, "prepared").await;
    tick(&worker, db, next, "submitting").await;
    node.lock().unwrap().lose_response = true;
    tick(&worker, db, next, "submitting").await;
    request(app, "DELETE", SETTINGS, session, Value::Null, 204).await;
    tick(&worker, db, next, "reconciling").await;
    request(
        app,
        "PUT",
        SETTINGS,
        session,
        json!({"did":CHOSEN,"issue_publication_claims":true}),
        200,
    )
    .await;
    tick(&worker, db, next, "reconciling").await;
    assert_eq!(node.lock().unwrap().submissions.len(), 4);
    node.lock().unwrap().status = "committed";
    tick(&worker, db, next, "committed").await;
    let unsigned = publish(app, session, "2.0.7", 0x6c, 201).await;
    let unsigned = unsigned["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE vellum_release_claims SET attempts=11 WHERE release_id=$1")
        .bind(unsigned)
        .execute(db)
        .await
        .unwrap();
    node.lock().unwrap().wrong_network = true;
    tick(&worker, db, unsigned, "failed").await;
    assert!(!worker.tick(db).await.unwrap());
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM vellum_release_claims WHERE signed_tx IS NOT NULL)"
        )
        .fetch_one(db)
        .await
        .unwrap()
    );
    server.abort();
}
