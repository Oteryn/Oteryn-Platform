use super::*;
use serde_json::Value;

#[test]
fn bridge_vector_706() -> Result<(), Box<dyn std::error::Error>> {
    let fixture: Value = serde_json::from_str(include_str!("../fixtures/bridge-vector-706.json"))?;
    let frame: Value =
        serde_json::from_str(include_str!("../recovery/fixtures/world-replay-frame.json"))?;
    let receipt = URL_SAFE_NO_PAD.decode(
        frame["payload"]["receipt_base64url"]
            .as_str()
            .ok_or(Error::Invalid)?,
    )?;
    let expected = Receipt::parse("node_receipt", &receipt)?;
    let vector = &fixture["vector"];
    assert_eq!(vector["dispatch_ref"], "706");
    for key in vector["post_order"].as_array().ok_or(Error::Invalid)? {
        let case = &vector["posts"][key.as_str().ok_or(Error::Invalid)?];
        let body = &case["body"];
        assert_eq!(
            dispatch::fingerprint(&canonical::encode_wire(body)?),
            case["body_sha256"]
        );
        assert_eq!(
            expected.matches(body, "world.state.set"),
            case["receipt_agreement"] == "matches"
        );
    }
    assert!(Receipt::parse("node_receipt", b"{}").is_err());
    Ok(())
}

#[derive(Default)]
struct Disclosure(std::sync::atomic::AtomicBool);

impl ReplayDisclosure for Disclosure {
    fn current<'a, 'db>(
        &'a self,
        _: &'a mut Transaction<'db, Postgres>,
        _: &'a dispatch::Delivery,
        _: OffsetDateTime,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + 'a>> {
        Box::pin(async { Ok(self.0.load(std::sync::atomic::Ordering::Relaxed)) })
    }
}

#[tokio::test]
async fn bridge_postgres_vector_706() -> Result<(), Box<dyn std::error::Error>> {
    bridge_postgres_vector_706_with_settlement(false, None).await
}

#[tokio::test]
async fn bridge_postgres_flag_off_settles_and_links() -> Result<(), Box<dyn std::error::Error>> {
    bridge_postgres_vector_706_with_settlement(true, None).await
}

/// A replayed receipt that leaves the effect unknown settles nothing either.
#[tokio::test]
async fn bridge_postgres_unconfirmed_termination_settles_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    bridge_postgres_vector_706_with_settlement(false, Some("SESSION_TERMINATION_UNCONFIRMED")).await
}

#[tokio::test]
async fn bridge_postgres_replayed_domain_refusal_settles() -> Result<(), Box<dyn std::error::Error>>
{
    bridge_postgres_vector_706_with_settlement(false, Some("CHAR_CMD_NAME_UNAVAILABLE")).await
}

async fn bridge_postgres_vector_706_with_settlement(
    settle_with_legacy: bool,
    replayed_refusal: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::control::control_http::{
        AgentBinding, router_with_dispatch,
        tests::{Database, post_dispatch},
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use ed25519_dalek::{Signer, SigningKey};
    use oteryn_internal_api::guard::{Binding, Identity, IdentityMap, VerifiedClient};
    use std::sync::Arc;
    use time::format_description::well_known::Rfc3339;
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::open()
        .await
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let result = async {
        let fixture: Value = serde_json::from_str(include_str!("../fixtures/bridge-vector-706.json"))?;
        let vector = &fixture["vector"];
        let frame: Value =
            serde_json::from_str(include_str!("../recovery/fixtures/world-replay-frame.json"))?;
        let encoded = frame["payload"]["receipt_base64url"].as_str().ok_or(Error::Invalid)?;
        let posts = &vector["posts"];
        let id = Uuid::parse_str(posts["matching_success"]["body"]["request_id"].as_str().ok_or(Error::Invalid)?)?;
        use sha2::{Digest, Sha256};
        let actor = Uuid::parse_str("019a5620-0000-7000-8000-000000000024")?;
        let revision = "019a5620-0000-7000-8000-000000000020";
        let route = frame["route"].as_str().ok_or(Error::Invalid)?;
        let world = route.strip_prefix("world/").ok_or(Error::Invalid)?;
        let original: Value = serde_json::from_str(include_str!(
            "../fixtures/admin-control-v1/vectors/phase-2/world.state.set-valid.json"
        ))?;
        let mut signed = original["request"].clone();
        signed["actor"]["admin_id"] = json!(actor);
        signed["actor"]["ip_hash"] = json!(hex::encode(Sha256::digest(b"192.0.2.1/32")));
        signed["actor"]["session_ref"] = json!(hex::encode(Sha256::digest([0x24; 32])));
        signed["target"]["world_id"] = json!(world);
        signed["request_id"] = json!(id);
        signed["admin_operation_id"] = json!(id);
        signed["signer_key_id"] = json!("fixture-platform");
        signed["nonce"] = json!(URL_SAFE_NO_PAD.encode(id.as_bytes()));
        signed["approvals"] = json!([{
            "approval_id":"019a5620-0000-7000-8000-000000000026",
            "admin_id":"019a5620-0000-7000-8000-000000000027",
            "approved_at":"2026-11-05T11:59:55Z",
        }]);
        signed["params"]["expected_revision"] = json!(revision);
        signed["params"]["preview_digest"] = json!(dispatch::fingerprint(&canonical::encode_wire(
            &json!([world,revision,"maintenance",[]]),
        )?));
        let unsigned = signer::adm_x1_signing_bytes(&signed)?;
        let signature = SigningKey::from_bytes(&[0x11; 32]).sign(&unsigned).to_bytes();
        signed["signature"] = json!(URL_SAFE_NO_PAD.encode(signature));
        let fingerprint = dispatch::fingerprint(&dispatch::exact_bytes(&signed)?);
        assert_eq!(fingerprint, vector["original_request_fingerprint"]);
        assert_eq!(intent_digest(&signed)?, frame["payload"]["evidence"]["intent_digest"]);
        sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,true,false)")
            .execute(&db.pool).await?;
        sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',10)")
            .bind(route).execute(&db.pool).await?;
        sqlx::query("INSERT INTO admin_control_agents
            (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
            VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),'[]',ARRAY[$1::text],'{}',10)")
            .bind(world).execute(&db.pool).await?;
        sqlx::query("INSERT INTO admin_control_requests
            (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,
             risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,
             status,agent_id,delivered_at)
            VALUES ($1,$1,'world.state.set',1,'command',$2,$3,decode(repeat('00',32),'hex'),false,
               'R3',$4,$5,$11,$6,$7,$8,'fixture-platform',$9,$10,'delivered','agent-a',$6)")
            .bind(id).bind(&signed["target"]).bind(&signed["params"]).bind(actor).bind(&signed["reason"])
            .bind(recovery::timestamp(signed["issued_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(recovery::timestamp(signed["expires_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(URL_SAFE_NO_PAD.decode(signed["nonce"].as_str().ok_or(Error::Invalid)?)?)
            .bind(unsigned).bind(signature.as_slice()).bind(&signed["approvals"]).execute(&db.pool).await?;
        let deliver_sql = "INSERT INTO audit_log (action,target,before,after,request_id)
            VALUES ('admin.control.transition',$1,'{\"status\":\"queued\"}',
            '{\"status\":\"delivered\",\"owner_epoch\":10}',$2) RETURNING id";
        let event: Uuid = sqlx::query_scalar(deliver_sql)
            .bind(id.to_string()).bind(id).fetch_one(&db.pool).await?;

        let now = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        let control_key = SigningKey::from_bytes(&[0x44; 32]);
        let result_key = SigningKey::from_bytes(&[0x22; 32]);
        let successor_key = SigningKey::from_bytes(&[0x33; 32]);
        let registry = json!([{
            "environment":"staging","key_id":"fixture-control","purpose":"control_evidence",
            "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(control_key.verifying_key()),
            "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
        },{
            "environment":"staging","key_id":"fixture-agent","purpose":"result",
            "agent_id":"agent-a","epochs":[10],"public_key":URL_SAFE_NO_PAD.encode(result_key.verifying_key()),
            "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
        },{
            "environment":"staging","key_id":"fixture-successor","purpose":"result",
            "agent_id":"agent-b","epochs":[11],"public_key":URL_SAFE_NO_PAD.encode(successor_key.verifying_key()),
            "not_before":0,"not_after":i64::MAX,"retired_at":null,"revoked_at":null
        }]).to_string();
        let control_peer = Identity::dns_san("game-control.staging.test")?;
        let disclosure = Arc::new(Disclosure::default());
        let evidence_app = recovery::evidence_router(recovery::Control {
            pool: db.pool.clone(),
            identities: Arc::new(IdentityMap::new(vec![Binding {
                identity:control_peer.clone(), group:"staging".into(),
            }])?),
            keys: Arc::new(recovery::Keys::parse(&registry)?),
            disclosure:Some(disclosure.clone()),
        });
        let evidence_post = |body:Value, verified:bool| {
            let app = evidence_app.clone();
            let peer = control_peer.clone();
            async move {
                let mut request = Request::post("/internal/v1/admin-control/delivery-evidence")
                    .body(Body::from(body.to_string()))?;
                if verified {
                    request.extensions_mut().insert(VerifiedClient::from_verified_tls13_http11(peer));
                }
                Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
            }
        };
        let mut evidence = frame["payload"]["evidence"].clone();
        evidence["attested_at"] = json!(now.format(&Rfc3339)?);
        evidence["original_request_fingerprint"] = json!(fingerprint);
        evidence["intent_digest"] = json!(intent_digest(&signed)?);
        evidence["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
            .sign(&signer::adm_x1_signing_bytes(&evidence)?).to_bytes()));
        let upload = json!({
            "kind":"bridge_bare_delivery","delivered_event_id":event,"evidence":evidence,"receipt_base64url":encoded,
        });
        assert_eq!(evidence_post(upload.clone(), false).await?.status(), StatusCode::FORBIDDEN);
        let mut malformed = upload.clone();
        malformed["receipt_base64url"] = json!("$");
        assert_eq!(evidence_post(malformed, true).await?.status(), StatusCode::BAD_REQUEST);
        assert_eq!(evidence_post(upload.clone(), true).await?.status(), StatusCode::NOT_FOUND);

        let signing: Uuid = sqlx::query_scalar(
            "INSERT INTO audit_log (action,target,actor,request_id,before,after)
             VALUES ('admin.control.phase2.signed',$1,$2,$3,'null','null') RETURNING id",
        ).bind(id.to_string()).bind(actor).bind(id).fetch_one(&db.pool).await?;
        sqlx::query("ALTER TABLE admin_control_deliveries ALTER COLUMN dispatch_ref RESTART WITH 706")
            .execute(&db.pool).await?;
        let binding = AgentBinding {
            allowed_worlds:vec![world.into()], allowed_nodes:vec![], agent_id:"agent-a".into(),
            identity:Identity::san("urn:test:agent-a")?,
            result_key:Some((result_key.verifying_key(), signer::Validity {not_before:0,not_after:i64::MAX})),
        };
        let app = router_with_dispatch(db.pool.clone(), true, vec![binding.clone()],
            store::Phase2Allowlist::default(), Some(Arc::new(dispatch::Registry::parse(&registry)?)))?;
        let legacy = router_with_dispatch(db.pool.clone(), true, vec![binding.clone()],
            store::Phase2Allowlist::default(), None)?;
        let stream = json!({"agent_id":"agent-a","owner_epoch":10,"request_id":id,
            "chunks":[{"index":0,"data":encoded}]});
        let first = post_dispatch(legacy.clone(), "stream", stream.clone(), true, None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let legacy_ack = to_bytes(first.into_body(), 1024).await?;
        for _ in 0..2 {
            let res = evidence_post(upload.clone(), true).await?;
            assert_eq!(res.status(), StatusCode::OK);
            let mapped:Value = serde_json::from_slice(&to_bytes(res.into_body(), 1024).await?)?;
            assert_eq!(mapped["dispatch_ref"], vector["dispatch_ref"]);
        }
        let mut revoked_registry: Value = serde_json::from_str(&registry)?;
        revoked_registry[0]["revoked_at"] = json!(now.unix_timestamp());
        let revoked = router_with_dispatch(
            db.pool.clone(), true, vec![binding.clone()], store::Phase2Allowlist::default(),
            Some(Arc::new(dispatch::Registry::parse(&revoked_registry.to_string())?)),
        )?;
        let revoked_result = post_dispatch(
            revoked, "results", posts["matching_success"]["body"].clone(), true, None,
        ).await;
        assert_eq!(revoked_result.status(), StatusCode::FORBIDDEN);
        assert_eq!(to_bytes(revoked_result.into_body(), 1024).await?.as_ref(),
            br#"{"error":{"code":"ADM_SIGNER_UNTRUSTED","retryable":false}}"#);

        let linked: Option<Uuid> = sqlx::query_scalar(
            "SELECT signing_event_id FROM admin_control_legacy_mappings WHERE dispatch_ref=706",
        ).fetch_one(&db.pool).await?;
        assert_eq!(linked, Some(signing));

        let legacy_retry = post_dispatch(legacy.clone(), "stream", stream.clone(), true, None).await;
        assert_eq!(legacy_retry.status(), StatusCode::OK);
        assert_eq!(to_bytes(legacy_retry.into_body(), 1024).await?, legacy_ack);
        let duplicate = post_dispatch(app.clone(), "stream", stream.clone(), true, None).await;
        assert_eq!(duplicate.status(), StatusCode::OK);
        assert_eq!(to_bytes(duplicate.into_body(), 1024).await?, legacy_ack);
        for (field, value, code) in [
            ("index",json!(1),"ADM_PRECONDITION_FAILED"),
            ("data",json!("YWJk"),"ADM_IDEMPOTENCY_CONFLICT"),
        ] {
            let mut changed = stream.clone();
            changed["chunks"][0][field] = value;
            let rejected = post_dispatch(app.clone(), "stream", changed, true, None).await;
            assert_eq!(rejected.status(), StatusCode::CONFLICT);
            assert_eq!(to_bytes(rejected.into_body(), 1024).await?.as_ref(),
                format!(r#"{{"error":{{"code":"{code}","retryable":false}}}}"#).as_bytes());
        }
        let complete_stream = {
            let mut tx = db.pool.begin().await?;
            let delivery = recovery::lock_dispatch(&mut tx, "staging", 706).await?;
            let now = recovery::db_now(&mut tx).await?;
            let outcome = recovery_mapping(&mut tx, &delivery, &recovery::Keys::parse(&registry)?, now).await;
            tx.commit().await?;
            outcome
        };
        let mut legacy_novel = stream.clone();
        legacy_novel["chunks"][0]["index"] = json!(2);
        let reply = post_dispatch(legacy.clone(), "stream", legacy_novel, true, None).await;
        assert_eq!(reply.status(), StatusCode::CONFLICT);
        assert_eq!(to_bytes(reply.into_body(), 1024).await?.as_ref(),
            br#"{"error":{"code":"ADM_PRECONDITION_FAILED","retryable":false}}"#);
        let stored_chunks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_control_stream_chunks WHERE request_id=$1",
        ).bind(id).fetch_one(&db.pool).await?;
        assert_eq!(stored_chunks, 1);
        let mut legacy_changed = stream.clone();
        legacy_changed["chunks"][0]["data"] = json!("YWJk");
        let reply = post_dispatch(legacy.clone(), "stream", legacy_changed, true, None).await;
        assert_eq!(reply.status(), StatusCode::CONFLICT);
        assert_eq!(to_bytes(reply.into_body(), 1024).await?.as_ref(),
            br#"{"error":{"code":"ADM_IDEMPOTENCY_CONFLICT","retryable":false}}"#);
        let mut unknown = stream;
        unknown["chunks"][0]["data"] = json!("$");
        assert_eq!(post_dispatch(app.clone(), "stream", unknown, true, None).await.status(), StatusCode::BAD_REQUEST);

        sqlx::query(
            "INSERT INTO admin_control_command_intents
             (id,requester,operation,target,params,reason,requester_evidence,dispatched)
             VALUES ($1,$2,'world.state.set',$3,$4,$5,'null',$1)",
        ).bind(id).bind(actor).bind(&signed["target"]).bind(&signed["params"])
            .bind(&signed["reason"]).execute(&db.pool).await?;
        let mut invalid_result = posts["matching_success"]["body"].clone();
        invalid_result["result"]["state"] = json!("open");
        invalid_result["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
            .sign(&signer::adm_x1_signing_bytes(&invalid_result)?).to_bytes()));
        let refused = post_dispatch(app.clone(), "results", invalid_result, true, None).await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
        let refused_state: (String, i64, i64) = sqlx::query_as(
            "SELECT status,
              (SELECT count(*) FROM admin_control_results WHERE request_id=$1),
              (SELECT count(*) FROM audit_log WHERE request_id=$1 AND action='console.command.result_refused')
             FROM admin_control_requests WHERE request_id=$1",
        ).bind(id).fetch_one(&db.pool).await?;
        assert_eq!(refused_state, ("delivered".into(), 0, 1));

        let mut malformed_result = posts["matching_success"]["body"].clone();
        malformed_result["unknown"] = json!(true);
        assert_eq!(post_dispatch(app.clone(), "results", malformed_result, true, None).await.status(), StatusCode::BAD_REQUEST);
        let mut progress = posts["matching_success"]["body"].clone();
        for field in ["completed_at", "effective_revision", "result"] {
            progress[field] = Value::Null;
        }
        progress["status"] = json!("accepted");
        progress["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
            .sign(&signer::adm_x1_signing_bytes(&progress)?).to_bytes()));
        assert_eq!(post_dispatch(app.clone(), "results", progress.clone(), true, None).await.status(), StatusCode::CONFLICT);

        progress["admin_operation_id"] = json!(Uuid::now_v7());
        progress["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
            .sign(&signer::adm_x1_signing_bytes(&progress)?).to_bytes()));
        for router in [&app, &legacy] {
            let reply = post_dispatch(router.clone(), "results", progress.clone(), true, None).await;
            assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
            assert_eq!(to_bytes(reply.into_body(), 1024).await?.as_ref(),
                br#"{"error":{"code":"ADM_INVALID_PARAMS","retryable":false}}"#);
        }

        let first_settlement = if settle_with_legacy { &legacy } else { &app };
        for (router, key, header) in [
            (&app, "signed_rejection", Some((dispatch::HEADER, dispatch::CONTRACT))),
            (&app, "wrong_result_digest", None),
            (&legacy, "wrong_result_digest", None),
            (first_settlement, "matching_success", None),
            (&app, "matching_success", None),
        ] {
            let case = &posts[key];
            let response = post_dispatch(router.clone(), "results", case["body"].clone(), true, header).await;
            let expected = if header.is_some() { &case["response"] } else { &case["v1_response"] };
            assert_eq!(u64::from(response.status().as_u16()), expected["status"]);
            assert_eq!(serde_json::from_slice::<Value>(&to_bytes(response.into_body(), 1024).await?)?, expected["body"]);
            let (status, terminal_count, outcome): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT r.status, (SELECT count(*) FROM admin_control_results WHERE request_id=$1), d.outcome
                 FROM admin_control_deliveries d JOIN admin_control_requests r ON r.request_id=d.logical_request_id
                 WHERE d.logical_request_id=$1",
            ).bind(id).fetch_one(&db.pool).await?;
            let settled = key == "matching_success";
            assert_eq!(status, if settled { "succeeded" } else { "delivered" });
            assert_eq!(terminal_count, i64::from(settled));
            assert_eq!(outcome.as_deref(), settled.then_some("ordinary_result"));
        }
        let mut install = json!({
            "contract":"oteryn.admin-install-confirmation.v1", "environment":"staging",
            "authority_revision":1, "admission_generation":1, "attested_at":now.format(&Rfc3339)?,
            "signer_key_id":"fixture-control", "signature":"",
        });
        install["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
            .sign(&signer::adm_x1_signing_bytes(&install)?).to_bytes()));
        assert_eq!(evidence_post(json!({"kind":"confirm_install","install":install}), true)
            .await?.status(), StatusCode::OK);
        let retry = post_dispatch(app, "results", posts["matching_success"]["body"].clone(), true, None).await;
        assert_eq!(retry.status(), StatusCode::OK);
        assert_eq!(to_bytes(retry.into_body(), 1024).await?.as_ref(), br#"{"status":"recorded"}"#);

        let replay_id = Uuid::now_v7();
        signed["request_id"] = json!(replay_id);
        signed["signature"] = json!(URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[0x11; 32])
            .sign(&signer::adm_x1_signing_bytes(&signed)?).to_bytes()));
        let bytes = dispatch::exact_bytes(&signed)?;
        let replay_hash = dispatch::fingerprint(&bytes);
        let history = dispatch::fingerprint(&canonical::encode_wire(&upload["evidence"])?);
        let replay: i64 = sqlx::query_scalar(
            "INSERT INTO admin_control_deliveries
             (environment,delivery_id,logical_request_id,admin_operation_id,signed_request,
              request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,history_ref)
             VALUES ('staging',$1,$2,$2,$3,$4,'replay_only',$5,'agent-a',10,1,$6)
             RETURNING dispatch_ref",
        ).bind(replay_id).bind(id).bind(bytes).bind(&replay_hash).bind(route)
            .bind(&history).fetch_one(&db.pool).await?;
        sqlx::query("UPDATE admin_control_route_owners SET agent_id='agent-b',owner_epoch=11 WHERE route=$1")
            .bind(route).execute(&db.pool).await?;
        let mut statement = json!({
            "contract":"oteryn.admin-ingress-continuation.v1","dispatch_ref":replay.to_string(),
            "request_fingerprint":replay_hash,"history_ref":history,"route":route,
            "original_agent_id":"agent-a","original_owner_epoch":10,
            "publisher_agent_id":"agent-b","publishing_epoch":11,"admission_generation":1,
            "attested_at":now.format(&Rfc3339)?,"signer_key_id":"fixture-control","signature":"",
        });
        let sign = |value:&mut Value| -> Result<(), signer::Error> {
            value["signature"] = json!(URL_SAFE_NO_PAD.encode(control_key
                .sign(&signer::adm_x1_signing_bytes(value)?).to_bytes()));
            Ok(())
        };
        sign(&mut statement)?;
        let send_continuation = |ingress| evidence_post(json!({"kind":"continue_ingress","ingress":ingress}), true);
        assert_eq!(send_continuation(statement.clone()).await?.status(), StatusCode::FORBIDDEN);
        disclosure.0.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut bad_epoch = statement.clone();
        bad_epoch["publishing_epoch"] = json!(0);
        assert_eq!(send_continuation(bad_epoch).await?.status(), StatusCode::BAD_REQUEST);
        let mut wrong_history = statement.clone();
        wrong_history["history_ref"] = json!(dispatch::fingerprint(b"wrong-history"));
        sign(&mut wrong_history)?;
        assert_eq!(send_continuation(wrong_history).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
        for _ in 0..2 {
            assert_eq!(send_continuation(statement.clone()).await?.status(), StatusCode::OK);
        }
        disclosure.0.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(send_continuation(statement).await?.status(), StatusCode::FORBIDDEN);
        let mut recover_request = json!({
            "contract":"oteryn.admin-disposition-recovery.v1",
            "dispatch_ref":"706",
            "request_fingerprint":fingerprint,
            "route":route,
            "disposition_id":Uuid::now_v7(),
            "body_sha256":dispatch::fingerprint(b"staged frame"),
            "attested_at":now.format(&Rfc3339)?,
            "signer_key_id":"fixture-control",
            "signature":"",
        });
        sign(&mut recover_request)?;
        // Model a gap in retained chunks to exercise recovery's independent check.
        sqlx::query("UPDATE admin_control_stream_chunks SET chunk_index=2 WHERE request_id=$1")
            .bind(id).execute(&db.pool).await?;
        let incomplete_stream = evidence_post(json!({
            "kind":"recover_disposition","recovery":recover_request,
            "publisher_agent_id":"agent-b","publishing_epoch":11,
        }), true).await?;

        let node_fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/admin-control-v1/vectors/phase-2/node.drain-valid.json"
        ))?;
        let node_id = Uuid::now_v7();
        let mut node_request = node_fixture["request"].clone();
        node_request["actor"]["admin_id"] = json!(actor);
        node_request["actor"]["ip_hash"] = signed["actor"]["ip_hash"].clone();
        node_request["actor"]["session_ref"] = signed["actor"]["session_ref"].clone();
        node_request["request_id"] = json!(node_id);
        node_request["admin_operation_id"] = json!(node_id);
        node_request["nonce"] = json!(URL_SAFE_NO_PAD.encode(node_id.as_bytes()));
        node_request["signer_key_id"] = json!("fixture-platform");
        let unsigned = signer::adm_x1_signing_bytes(&node_request)?;
        let signature = SigningKey::from_bytes(&[0x11; 32]).sign(&unsigned).to_bytes();
        node_request["signature"] = json!(URL_SAFE_NO_PAD.encode(signature));
        let params_digest: [u8; 32] = Sha256::digest(b"{}").into();
        sqlx::query(
            "INSERT INTO admin_control_requests
             (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,
              dry_run,risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,
              canonical_envelope,signature,status,agent_id,delivered_at)
             VALUES ($1,$1,'node.drain',1,'command',$2,$3,$4,false,'R2',$5,$6,'[]',
                     $7,$8,$9,'fixture-platform',$10,$11,'delivered','agent-a',$7)",
        ).bind(node_id).bind(&node_request["target"]).bind(&node_request["params"])
            .bind(params_digest.as_slice())
            .bind(actor).bind(&node_request["reason"])
            .bind(recovery::timestamp(node_request["issued_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(recovery::timestamp(node_request["expires_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(node_id.as_bytes().as_slice()).bind(unsigned).bind(signature.as_slice())
            .execute(&db.pool).await?;
        let node_event: Uuid = sqlx::query_scalar(deliver_sql)
            .bind(node_id.to_string()).bind(node_id).fetch_one(&db.pool).await?;
        sqlx::query(
            "INSERT INTO audit_log (action,target,actor,request_id,before,after)
             VALUES ('admin.control.phase2.signed',$1,$2,$3,'null','null')",
        ).bind(node_id.to_string()).bind(actor).bind(node_id).execute(&db.pool).await?;
        let mut receipt = posts["matching_success"]["body"].clone();
        receipt["request_id"] = json!(node_id);
        receipt["admin_operation_id"] = json!(node_id);
        receipt["effective_revision"] = Value::Null;
        receipt["completed_at"] = json!("2026-11-05T12:00:10Z");
        receipt["result"] = node_fixture["result"].clone();
        if let Some(code) = replayed_refusal {
            receipt["status"] = json!("failed");
            receipt["result"] = Value::Null;
            receipt["error"] = json!({"code":code,"message":"Refused","retryable":false});
        }
        receipt["signature"] = json!(URL_SAFE_NO_PAD.encode(result_key
            .sign(&signer::adm_x1_signing_bytes(&receipt)?).to_bytes()));
        let receipt = canonical::encode_wire(&receipt)?;
        let mut node_evidence = upload["evidence"].clone();
        node_evidence["original_request_id"] = json!(node_id);
        node_evidence["admin_operation_id"] = json!(node_id);
        node_evidence["original_request_fingerprint"] = json!(dispatch::fingerprint(&dispatch::exact_bytes(&node_request)?));
        node_evidence["intent_digest"] = json!(intent_digest(&node_request)?);
        node_evidence["receipt_kind"] = json!("agent_result");
        node_evidence["receipt_sha256"] = json!(dispatch::fingerprint(&receipt));
        let node_upload = |evidence| json!({
            "kind":"bridge_bare_delivery","delivered_event_id":node_event,
            "evidence":evidence,"receipt_base64url":URL_SAFE_NO_PAD.encode(&receipt),
        });
        let invalid = evidence_post(node_upload(node_evidence.clone()), true).await?;
        sign(&mut node_evidence)?;
        let response = evidence_post(node_upload(node_evidence.clone()), true).await?;
        assert_eq!(
            (complete_stream.is_ok(), incomplete_stream.status(), response.status(), invalid.status()),
            (true, StatusCode::UNPROCESSABLE_ENTITY, StatusCode::OK, StatusCode::FORBIDDEN),
        );
        let mapped: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
        assert_eq!(mapped["route"], route);
        assert_eq!(mapped["original_agent_id"], "agent-a");
        assert_eq!(mapped["original_owner_epoch"], 10);

        let _: Uuid = sqlx::query_scalar(deliver_sql)
            .bind(id.to_string()).bind(id).fetch_one(&db.pool).await?;
        assert_eq!(evidence_post(upload, true).await?.status(), StatusCode::NOT_FOUND);
        let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_publisher_grants")
            .fetch_one(&db.pool).await?;
        assert_eq!(grants, 0);
        let reference = recovery::reference(mapped["dispatch_ref"].as_str().ok_or(Error::Invalid)?)?;
        sqlx::query(
            "INSERT INTO admin_control_command_intents
             (id,requester,operation,target,params,reason,requester_evidence,dispatched)
             SELECT request_id,actor,operation,target,params,reason,'null',request_id
             FROM admin_control_requests WHERE request_id=$1",
        ).bind(node_id).execute(&db.pool).await?;
        let node = node_request["target"]["node_id"].as_str().ok_or(Error::Invalid)?;
        sqlx::query("UPDATE admin_control_admission SET admission_generation=2,draining=false WHERE environment='staging'")
            .execute(&db.pool).await?;
        sqlx::query("INSERT INTO admin_control_node_worlds VALUES ('staging',$1,$2::text::uuid)")
            .bind(node).bind(world).execute(&db.pool).await?;
        sqlx::query(
            "INSERT INTO admin_control_agents
            (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
            VALUES ('agent-b','fixture',decode(repeat('00',32),'hex'),'[]',ARRAY[$1::text],ARRAY[$2::text],11)",
        ).bind(world).bind(node).execute(&db.pool).await?;
        sqlx::query(
            "INSERT INTO admin_control_dispatch_sessions
             VALUES ('staging','agent-b',11,'oteryn.admin-dispatch.v1',true,'fixture-successor',$1,2)",
        ).bind(successor_key.verifying_key().as_bytes().as_slice()).execute(&db.pool).await?;
        let identity = Identity::san("urn:test:agent-b")?;
        let settlement_app = router_with_dispatch(
            db.pool.clone(), true, vec![AgentBinding {
                allowed_worlds:vec![world.into()], allowed_nodes:vec![node.into()], agent_id:"agent-b".into(),
                identity:identity.clone(), result_key: None,
            }],
            store::Phase2Allowlist::default(),
            Some(Arc::new(dispatch::Registry::parse(&registry)?)),
        )?;
        let payload = node_upload(node_evidence);
        let historical = json!({
            "contract":"oteryn.admin-delivery-disposition.v1",
            "dispatch_ref":reference.to_string(), "disposition_id":Uuid::now_v7(),
            "request_fingerprint":mapped["request_fingerprint"], "route":route,
            "request_id":node_id, "admin_operation_id":node_id,
            "recorded_at":now.format(&Rfc3339)?, "kind":"historical_replay",
            "payload":{"evidence":payload["evidence"], "receipt_base64url": payload["receipt_base64url"]},
        });
        let frame_bytes = canonical::encode_wire(&historical)?;
        let body_hash = dispatch::fingerprint(&frame_bytes);
        let mut recovery = json!({
            "contract":"oteryn.admin-disposition-recovery.v1",
            "dispatch_ref":reference.to_string(),"request_fingerprint":mapped["request_fingerprint"],
            "route":route,"disposition_id":historical["disposition_id"], "body_sha256":body_hash,
            "attested_at":now.format(&Rfc3339)?,"signer_key_id":"fixture-control","signature":"",
        });
        sign(&mut recovery)?;
        let recover_frame = || evidence_post(json!({
            "kind":"recover_disposition", "recovery":recovery,
            "publisher_agent_id":"agent-b","publishing_epoch":11,
        }), true);
        assert_eq!(recover_frame().await?.status(), StatusCode::FORBIDDEN);
        let session = recovery::authorize_recovery_for_test(&db.pool, node_id, reference, "node.drain").await?;
        assert_eq!(recover_frame().await?.status(), StatusCode::OK);
        assert_eq!(recover_frame().await?.status(), StatusCode::FORBIDDEN);

        let mut proof = json!({
            "contract":"oteryn.admin-publication.v1","purpose":"disposition",
            "dispatch_ref":reference.to_string(),"request_fingerprint":mapped["request_fingerprint"],
            "route":route,"body_sha256":body_hash,"publisher_agent_id":"agent-b","publishing_epoch":11,
            "signature":"",
        });
        proof["signature"] = json!(URL_SAFE_NO_PAD.encode(successor_key
            .sign(&signer::adm_x1_signing_bytes(&proof)?).to_bytes()));
        let proof = URL_SAFE_NO_PAD.encode(canonical::encode_wire(&proof)?);
        let publish = || {
            let app = settlement_app.clone();
            let identity = identity.clone();
            let bytes = frame_bytes.clone();
            let proof = proof.clone();
            async move {
                let mut request = Request::post("/internal/v1/admin-control/delivery-dispositions")
                    .header("content-type","application/json")
                    .header("oteryn-admin-publication",proof).body(Body::from(bytes))?;
                request.extensions_mut().insert(VerifiedClient::from_verified_tls13_http11(identity));
                request.extensions_mut().insert(crate::control::control_http::VerifiedAgent::from_verified_certificate_cn(
                    "oteryn-admin-agent/agent-b").map_err(|_| Error::Forbidden)?);
                Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request).await?)
            }
        };
        let expected_ack = canonical::encode_wire(&json!({
            "status":"recorded","disposition_id":historical["disposition_id"],
            "dispatch_ref":reference.to_string(),"body_sha256":body_hash,
        }))?;
        if replayed_refusal == Some("SESSION_TERMINATION_UNCONFIRMED") {
            assert_eq!(publish().await?.status(), StatusCode::BAD_REQUEST);
            let untouched: (String, Option<String>, i64, i64) = sqlx::query_as(
                "SELECT r.status,d.outcome,
                    (SELECT count(*) FROM admin_control_results WHERE request_id=r.request_id),
                    (SELECT count(*) FROM admin_control_dispositions WHERE dispatch_ref=$2)
                 FROM admin_control_requests r
                 JOIN admin_control_deliveries d ON d.logical_request_id=r.request_id
                 WHERE r.request_id=$1 AND d.dispatch_ref=$2",
            ).bind(node_id).bind(reference).fetch_one(&db.pool).await?;
            assert_eq!(untouched, ("delivered".into(), None, 0, 0));
            return Ok(());
        }
        for _ in 0..2 {
            let response = publish().await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(to_bytes(response.into_body(), 1024).await?.as_ref(), expected_ack);
        }
        let settled: (String, String, i64, Vec<u8>) = sqlx::query_as(
            "SELECT r.status,d.outcome,
                (SELECT count(*) FROM admin_control_results WHERE request_id=r.request_id),s.acknowledgement
             FROM admin_control_requests r
             JOIN admin_control_deliveries d ON d.logical_request_id=r.request_id
             JOIN admin_control_dispositions s USING (environment, dispatch_ref)
             WHERE r.request_id=$1 AND d.dispatch_ref=$2",
        ).bind(node_id).bind(reference).fetch_one(&db.pool).await?;
        let status = if replayed_refusal.is_some() { "failed" } else { "succeeded" };
        assert_eq!(settled, (status.into(), "historical_replay".into(), 1, expected_ack));
        sqlx::query("DELETE FROM web_sessions WHERE session_id=$1").bind(session).execute(&db.pool).await?;
        assert_eq!(publish().await?.status(), StatusCode::FORBIDDEN);
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT revoked_at IS NOT NULL FROM admin_control_publisher_grants WHERE dispatch_ref=$1",
        ).bind(reference).fetch_one(&db.pool).await?);
        Ok::<_, Box<dyn std::error::Error>>(())
    }.await;
    db.close().await;
    result
}
