use super::*;
use serde_json::Value;

#[test]
fn gpo0_replay_vectors() -> Result<(), Box<dyn std::error::Error>> {
    let vectors: Value =
        serde_json::from_str(include_str!("../fixtures/replay/wire-704-705.json"))?;
    let now = timestamp("2026-11-05T12:00:10Z")?;
    let keys = key_registry(now, false)?;
    for case in ["704", "705"] {
        let vector = &vectors[case];
        let evidence = &vector["frame"]["payload"]["evidence"];
        let verified: Evidence = serde_json::from_value(evidence.clone())?;
        assert!(verified.validate("staging").is_ok());
        assert!(matches!(verified.validate("test"), Err(Error::Forbidden)));
        verified.verify(&keys.1, "staging", now)?;
        let receipt = vector["frame"]["payload"]["receipt_base64url"]
            .as_str()
            .ok_or(Error::Invalid)?;
        assert_eq!(
            dispatch::fingerprint(&URL_SAFE_NO_PAD.decode(receipt)?),
            verified.receipt_sha256
        );
        assert_eq!(
            effect_command_digest(&vector["historical_request"])?,
            evidence["intent_digest"]
        );
        assert_eq!(
            effect_command_digest(&vector["request"])?,
            evidence["intent_digest"]
        );
        assert_eq!(
            dispatch::fingerprint(&canonical::encode_wire(&vector["request"])?),
            vector["poll_item"]["assignment"]["request_fingerprint"]
        );
    }
    assert!(effect_command_digest(&serde_json::json!({"params":[]})).is_err());
    Ok(())
}
#[test]
fn gpo0_replay_exact_header() -> Result<(), Error> {
    use axum::http::{HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    assert_eq!(lookup_ref(&headers, false, 0, 1)?, None);
    headers.insert(HEADER, HeaderValue::from_static("704"));
    assert_eq!(lookup_ref(&headers, true, 0, 1)?, Some(704));
    assert!(lookup_ref(&headers, true, 1, 1).is_err());
    assert!(lookup_ref(&headers, true, 0, 2).is_err());
    assert!(lookup_ref(&headers, false, 0, 1).is_err());
    headers.append(HEADER, HeaderValue::from_static("704"));
    assert!(lookup_ref(&headers, true, 0, 1).is_err());
    headers.insert(HEADER, HeaderValue::from_static("0704"));
    assert!(lookup_ref(&headers, true, 0, 1).is_err());
    Ok(())
}

#[tokio::test]
async fn gpo0_replay_flag_off_channel_bytes() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let pool = sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    use super::super::control_http::{self, AgentBinding, VerifiedAgent};
    use oteryn_internal_api::guard::{Identity, VerifiedClient};
    let identity = Identity::dns_san("agent-a.staging.test")?;
    let router = control_http::router(
        pool,
        true,
        vec![AgentBinding {
            agent_id: "agent-a".into(),
            identity: identity.clone(),
            allowed_worlds: Vec::new(),
            allowed_nodes: Vec::new(),
            result_key: None,
        }],
    )?;
    let mut responses = Vec::new();
    for header in [None, Some("704")] {
        let mut request = Request::post("/internal/v1/admin-control/channel")
            .header("content-type", "application/json");
        if let Some(value) = header {
            request = request.header(HEADER, value);
        }
        let mut request = request.body(Body::from(
            r#"{"agent_id":"agent-a","owner_epoch":10,"wait_seconds":0,"limit":1}"#,
        ))?;
        request.extensions_mut().insert(
            VerifiedAgent::from_verified_certificate_cn("oteryn-admin-agent/agent-a")
                .map_err(|_| Error::Invalid)?,
        );
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
        let response = router.clone().oneshot(request).await?;
        responses.push((
            response.status(),
            response.headers().clone(),
            to_bytes(response.into_body(), 1024).await?,
        ));
    }
    assert_eq!(responses[0].0, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(responses[0], responses[1]);
    Ok(())
}

fn key_registry(
    now: OffsetDateTime,
    revoked: bool,
) -> Result<recovery::Keys, Box<dyn std::error::Error>> {
    use ed25519_dalek::SigningKey;
    let control = SigningKey::from_bytes(&[0x44; 32]);
    let result = SigningKey::from_bytes(&[0x22; 32]);
    let secondary = SigningKey::from_bytes(&[0x45; 32]);
    let successor = SigningKey::from_bytes(&[0x33; 32]);
    Ok(recovery::Keys::parse(&json!([
        {"environment":"staging","key_id":"fixture-control","purpose":"control_evidence",
         "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(control.verifying_key().as_bytes()),
         "not_before":now.unix_timestamp() - 600,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
        {"environment":"staging","key_id":"secondary-control","purpose":"control_evidence",
         "agent_id":null,"epochs":[],"public_key":URL_SAFE_NO_PAD.encode(secondary.verifying_key().as_bytes()),
         "not_before":now.unix_timestamp() - 86400,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":if revoked { Some(now.unix_timestamp()) } else { None }},
        {"environment":"staging","key_id":"fixture-result","purpose":"result",
         "agent_id":"agent-a","epochs":[10],"public_key":URL_SAFE_NO_PAD.encode(result.verifying_key().as_bytes()),
         "not_before":now.unix_timestamp() - 86400,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
        {"environment":"staging","key_id":"fixture-successor","purpose":"result",
         "agent_id":"agent-b","epochs":[11],"public_key":URL_SAFE_NO_PAD.encode(successor.verifying_key().as_bytes()),
         "not_before":now.unix_timestamp() - 600,"not_after":now.unix_timestamp() + 600,"retired_at":null,"revoked_at":null},
    ]).to_string())?)
}

#[tokio::test]
async fn gpo0_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("704").await
}

#[tokio::test]
async fn gpo0_account_ban_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("705").await
}

/// A staff ban whose receipt was lost: its evidence stays recordable and replayable.
#[tokio::test]
async fn gpo15_staff_ban_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("staff").await
}

/// The same for a correction of one character.
#[tokio::test]
async fn gpo2_staff_rename_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("rename").await
}

/// A rename that two people sent earlier is read without repeating its approval.
#[tokio::test]
async fn gpo2_approved_staff_rename_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("rename-approved").await
}

#[tokio::test]
async fn gpo7_item_compensation_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("compensate").await
}

#[tokio::test]
async fn gpo7_item_confiscation_replay_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("confiscate").await
}

/// The first approval is still fresh here, so no new one is asked for.
#[tokio::test]
async fn gpo15_staff_replay_refuses_the_owner_postgres() -> Result<(), Box<dyn std::error::Error>> {
    postgres_replay_fixture("staff-fresh").await
}

/// The world vector's delivery with a signed Agent result for one character.
fn character_vector(vectors: &Value, name: &str) -> Value {
    let (operation, permission, risk, params, result) = match name {
        "staff" | "staff-fresh" => (
            "staff.ban",
            "game.sanction.ban",
            "R4",
            json!({"sanction_id":"019a5620-0000-7000-8000-000000000014", "sanction_revision":3,
                   "expires_at":null, "evidence_refs":["case:42"]}),
            json!({"sanction_id":"019a5620-0000-7000-8000-000000000014", "sanction_revision":3,
                   "enforcement":"applied"}),
        ),
        "compensate" => (
            catalog::COMPENSATE,
            "game.player.item.compensate",
            "R3",
            json!({
                "expected_inventory_revision": "11", "item_definition_key": "item:sword",
                "definition_revision": "r1", "quantity": 2, "provenance_ref": "loss-log:9",
                "line_id": "line-1", "loss_id": "loss-1", "expected_loss_revision": "3",
            }),
            json!({"item_instance_id":"item-7", "quantity":2, "inventory_revision":"12",
                   "custody_revision":"1", "loss_revision":"4", "remaining_quantity":0}),
        ),
        "confiscate" => (
            catalog::CONFISCATE,
            "game.player.item.confiscate",
            "R4",
            json!({
                "expected_inventory_revision": "11", "item_definition_key": "item:sword",
                "definition_revision": "r1", "quantity": 1, "provenance_ref": "trade-log:9",
                "line_id": "line-1", "item_instance_id": "item-1",
                "custody_location": "character_backpack", "expected_custody_revision": "4",
            }),
            json!({"item_instance_id":"item-1", "quantity":1, "inventory_revision":"12",
                   "custody_revision":"5"}),
        ),
        _ => (
            catalog::RENAME,
            "game.player.rename.staff",
            "R3",
            json!({"expected_character_revision":"8", "requested_name":"Aldric Vale",
                   "evidence_ref":"case:42"}),
            json!({"previous_name":"Test Character", "name":"Aldric Vale",
                   "character_revision":"9", "projection_epoch":"1", "projection_revision":"9"}),
        ),
    };
    let mut vector = vectors["704"].clone();
    let request = &mut vector["historical_request"];
    let digest = request["params"]["preview_digest"].take();
    request["operation"] = json!(operation);
    request["risk_class"] = json!(risk);
    request["actor"]["permission"] = json!(permission);
    request["target"]["character_id"] = json!("019a5620-0000-7000-8000-000000000012");
    request["target"]["account_ref"] = json!("019a5620-0000-7000-8000-000000000013");
    request["reason"]["ticket_ref"] = json!("CASE-42");
    request["params"] = params;
    request["params"]["preview_digest"] = digest;
    let receipt = json!({
        "request_id":request["request_id"], "admin_operation_id":request["admin_operation_id"],
        "status":"succeeded", "error":null, "result":result,
        "dry_run_preview":null, "game_ledger_id":null, "audit_event_ids":[],
        "effective_revision":null, "progress":null, "completed_at":request["issued_at"],
        "agent_id":"agent-a", "agent_build":"fixture", "signature":"",
    });
    vector["frame"]["payload"]["receipt_base64url"] =
        json!(URL_SAFE_NO_PAD.encode(receipt.to_string()));
    vector["frame"]["payload"]["evidence"]["receipt_kind"] = json!("agent_result");
    vector
}

async fn postgres_replay_fixture(vector: &str) -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("replay_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = exercise(&pool, vector).await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    result
}

fn sign(value: &mut Value, seed: u8) -> Result<(), signer::Error> {
    use ed25519_dalek::{Signer, SigningKey};
    let signature = SigningKey::from_bytes(&[seed; 32]).sign(&signer::adm_x1_signing_bytes(value)?);
    value["signature"] = json!(URL_SAFE_NO_PAD.encode(signature.to_bytes()));
    Ok(())
}

async fn stale_channel_contact(pool: &PgPool, agent_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE admin_control_agents SET last_seen_at='-infinity' WHERE agent_id=$1")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn assert_live_channel_contact(pool: &PgPool, agent_id: &str) -> Result<(), sqlx::Error> {
    let live: bool = sqlx::query_scalar(
        "SELECT last_seen_at > clock_timestamp()-interval '30 seconds'
         FROM admin_control_agents WHERE agent_id=$1",
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await?;
    assert!(
        live,
        "replay channel poll did not refresh contact for {agent_id}"
    );
    Ok(())
}

async fn exercise(pool: &PgPool, vector: &str) -> Result<(), Box<dyn std::error::Error>> {
    use crate::control::commands::tests::staff;
    use ed25519_dalek::SigningKey;
    oteryn_db::migrate(pool).await?;
    let vectors: Value =
        serde_json::from_str(include_str!("../fixtures/replay/wire-704-705.json"))?;
    let fixture = match vector {
        "704" | "705" => vectors[vector].clone(),
        name => character_vector(&vectors, name),
    };
    let mut request = fixture["historical_request"].clone();
    let mut evidence = fixture["frame"]["payload"]["evidence"].clone();
    let fixture_receipt = fixture["frame"]["payload"]["receipt_base64url"]
        .as_str()
        .ok_or(Error::Invalid)?;
    let mut receipt: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(fixture_receipt)?)?;
    let actor = staff(pool, 41, true).await?;
    let unscoped = staff(pool, 42, true).await?;
    let approver = staff(pool, 43, true).await?;
    let reader = staff(pool, 45, true).await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(unscoped.account)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
        SELECT id, unnest(ARRAY['game.world.config','game.world.read','game.ops.read',
                                 'game.sanction.ban','game.sanction.read','game.player.read',
                                 'game.player.rename.staff','game.player.item.compensate',
                                 'game.player.item.confiscate'])
        FROM roles WHERE key='game_operator' ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await?;
    let now = db_now(&mut pool.begin().await?)
        .await?
        .replace_nanosecond(0)?;
    let issued = now
        - if !matches!(vector, "705" | "staff-fresh") {
            Duration::hours(2)
        } else {
            Duration::seconds(12)
        };
    let expiry = issued + Duration::seconds(60);
    let work: Uuid = request["request_id"]
        .as_str()
        .ok_or(Error::Invalid)?
        .parse()?;
    let world = request["target"]["world_id"].as_str().map(str::to_owned);
    let route = world
        .as_ref()
        .map_or_else(|| "global".into(), |world| format!("world/{world}"));
    let operation = request["operation"]
        .as_str()
        .ok_or(Error::Invalid)?
        .to_owned();
    let approval_id = Uuid::now_v7();
    request["actor"]["admin_id"] = json!(actor.account);
    let owner = staff(pool, 44, true).await?;
    if vector == "staff-fresh" {
        request["target"]["account_ref"] = json!(owner.account);
    }
    request["issued_at"] = json!(signing_time(issued)?);
    request["expires_at"] = json!(signing_time(expiry)?);
    let single = operation == "character.rename.staff";
    let approvals = if single && vector == "rename" {
        // The request of the one-person flow carries no approval.
        request["approvals"] = json!([]);
        Vec::new()
    } else if world.is_some() {
        request["approvals"][0] = json!({"admin_id":approver.account,"approved_at":signing_time(issued)?,"approval_id":approval_id});
        vec![store::Approval {
            approval_id,
            approver: approver.account,
            approved_at: issued,
            preview_digest: URL_SAFE_NO_PAD.decode(
                request["params"]["preview_digest"]
                    .as_str()
                    .ok_or(Error::Invalid)?,
            )?,
            decision: store::Decision::Approved,
        }]
    } else {
        Vec::new()
    };
    sign(&mut request, 0x11)?;
    sqlx::query(
        "INSERT INTO admin_control_agents
        (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
        VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),$2,$1,'{}',10)",
    )
    .bind(world.clone().into_iter().collect::<Vec<_>>())
    .bind(json!([{"operation":operation,"operation_version":1,"kind":"command"}]))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO admin_control_requests
        (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,
         risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,
         status,agent_id,delivered_at)
         VALUES ($1,$13,$14,1,'command',$2,$3,$4,false,$15,$5,$6,$7,$8,$9,$10,
                  'fixture-platform',$11,$12,'delivered','agent-a',$8)")
        .bind(work).bind(&request["target"]).bind(&request["params"])
        .bind(signer::params_digest(&canonical::Json(request["params"].clone()))?.as_slice())
        .bind(actor.account).bind(&request["reason"]).bind(json!(approvals)).bind(issued).bind(expiry)
        .bind(URL_SAFE_NO_PAD.decode(request["nonce"].as_str().ok_or(Error::Invalid)?)?)
        .bind(signer::adm_x1_signing_bytes(&request)?)
        .bind(URL_SAFE_NO_PAD.decode(request["signature"].as_str().ok_or(Error::Invalid)?)?)
        .bind(request["admin_operation_id"].as_str().ok_or(Error::Invalid)?.parse::<Uuid>()?)
        .bind(&operation).bind(request["risk_class"].as_str())
        .execute(pool).await?;
    sqlx::query(r#"INSERT INTO audit_log (action,target,before,after,request_id,actor) VALUES
        ('admin.control.transition',$1,'{"status":"queued"}','{"status":"delivered","owner_epoch":10}',$2,NULL),
        ('admin.control.phase2.signed',$1,'null','null',$2,$3)"#)
        .bind(work.to_string()).bind(work).bind(actor.account).execute(pool).await?;
    sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,false,true)")
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging',$1,'agent-a',10)")
        .bind(&route)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO admin_control_dispatch_sessions VALUES
        ('staging','agent-a',10,$1,true,'fixture-result',$2,1)",
    )
    .bind(dispatch::CONTRACT)
    .bind(
        SigningKey::from_bytes(&[0x22; 32])
            .verifying_key()
            .as_bytes()
            .as_slice(),
    )
    .execute(pool)
    .await?;
    receipt["completed_at"] = json!(signing_time(issued)?);
    if vector != "704" {
        sign(&mut receipt, 0x22)?;
    }
    let receipt = bytes(&receipt)?;
    let wire_receipt = URL_SAFE_NO_PAD.encode(&receipt);
    evidence["attested_at"] = json!(signing_time(now)?);
    evidence["receipt_sha256"] = json!(dispatch::fingerprint(&receipt));
    evidence["original_request_fingerprint"] = json!(dispatch::fingerprint(&bytes(&request)?));
    evidence["intent_digest"] = json!(effect_command_digest(&request)?);
    sign(&mut evidence, 0x44)?;
    let keys = key_registry(now, false)?;
    for field in [
        "receipt_sha256",
        "intent_digest",
        "original_request_fingerprint",
    ] {
        let mut changed = evidence.clone();
        changed[field] = json!(dispatch::fingerprint(b"other"));
        sign(&mut changed, 0x44)?;
        let changed = serde_json::from_value(changed)?;
        assert!(matches!(
            attest(pool, &keys, "staging", &changed, &wire_receipt).await,
            Err(error) if matches!((field, &error),
                ("receipt_sha256", Error::BadSignature) |
                ("intent_digest" | "original_request_fingerprint", Error::Conflict))
        ));
    }
    let parsed: Evidence = serde_json::from_value(evidence.clone())?;
    assert!(matches!(
        attest(pool, &keys, "staging", &parsed, "*").await,
        Err(Error::Invalid)
    ));
    attest(pool, &keys, "staging", &parsed, &wire_receipt).await?;
    attest(pool, &keys, "staging", &parsed, &wire_receipt).await?;
    let hash = dispatch::fingerprint(&bytes(&evidence)?);
    let mut ring = signer::KeyRing::new(true);
    ring.add(signer::AdminKey::new(
        "platform-admin-signer-1".into(),
        SigningKey::from_bytes(&[0x11; 32]),
        signer::Validity {
            not_before: now.unix_timestamp() - 600,
            not_after: now.unix_timestamp() + 600,
        },
    )?)?;
    let make = |reader, history_ref| Authorization {
        reader,
        history_ref,
    };
    let ring = std::sync::Arc::new(ring);
    let signing = (ring.as_ref(), "platform-admin-signer-1");
    let phase2 = store::Phase2Allowlist::new(vec![if world.is_some() {
        operation.clone()
    } else {
        "world.state.set".into()
    }])?;
    assert!(matches!(
        issue(pool, make(unscoped, &hash), signing, &keys, &phase2, None).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        issue(pool, make(actor, "bad"), signing, &keys, &phase2, None).await,
        Err(Error::Invalid)
    ));
    let unknown = dispatch::fingerprint(b"unknown");
    assert!(matches!(
        issue(pool, make(actor, &unknown), signing, &keys, &phase2, None).await,
        Err(Error::Missing)
    ));
    // Contract lines 101 and 111–113 bind disclosure to the current reader.
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1 OR account_id=$2")
        .bind(actor.account)
        .bind(approver.account)
        .execute(pool)
        .await?;
    assert!(matches!(
        issue(pool, make(reader, &hash), signing, &keys, &phase2, None).await,
        Err(Error::Forbidden)
    ));
    // A new proof from the bound actor refreshes issuance without reviving
    // the old actor session or binding disclosure to that actor.
    let renewed_actor_hash = [46_u8; 32];
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,
                absolute_expires_at,data,authorization_generation)
         SELECT $2,id,'replay actor confirmation',repeat('a',64),now()+interval '5 minutes',
                now()+interval '5 minutes','{\"mfa_grant\":\"grant-41\"}',native_security_generation
         FROM accounts WHERE id=$1",
    )
    .bind(actor.account)
    .bind(renewed_actor_hash.as_slice())
    .execute(pool)
    .await?;
    let session_ref = commands::session_ref(&renewed_actor_hash);
    // Put the cutoff in the last millisecond of the second and straddle it at database precision.
    let confirmation_cutoff = now.replace_nanosecond(999_500_000)?;
    for (created_at, eligible) in [
        (confirmation_cutoff - Duration::microseconds(1), true),
        (confirmation_cutoff + Duration::microseconds(1), false),
    ] {
        let mut tx = pool.begin().await?;
        let (saved_work, _) = original(&mut tx, "staging", work, &parsed).await?;
        sqlx::query(
            "INSERT INTO audit_log(request_id,actor,action,target,before,after,created_at)
             VALUES($1,$2,$3,$4,'null',$5,$6)",
        )
        .bind(work)
        .bind(actor.account)
        .bind(ACTOR_CONFIRMED)
        .bind(&session_ref)
        .bind(json!({"history_ref":hash}))
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        let confirmation =
            confirmed_actor(pool, &mut tx, &saved_work, &hash, confirmation_cutoff).await;
        if eligible {
            let signer = confirmation?;
            assert_eq!(signer.session_ref, session_ref);
            assert_eq!(signer.step_up_at, Some(signing_time(created_at)?));
            assert!(matches!(
                confirmed_actor(pool, &mut tx, &saved_work, &hash, confirmation_cutoff).await,
                Err(Error::Forbidden)
            ));
        } else {
            assert!(matches!(confirmation, Err(Error::Forbidden)));
        }
        tx.rollback().await?;
    }
    let confirm_history = |history_ref: &str| {
        let entry = audit::Entry {
            context: audit::AuditContext {
                actor: Some(actor.account),
                request_id: work,
            },
            action: ACTOR_CONFIRMED,
            target: &session_ref,
            before: Value::Null,
            after: json!({"history_ref":history_ref}),
        };
        async move {
            let mut tx = pool.begin().await?;
            audit::append(&mut tx, entry).await?;
            tx.commit().await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        }
    };
    confirm_history(&hash).await?;
    if vector == "staff-fresh" {
        assert!(matches!(
            issue(pool, make(owner, &hash), signing, &keys, &phase2, None).await,
            Err(Error::Forbidden)
        ));
        issue(pool, make(reader, &hash), signing, &keys, &phase2, None).await?;
        return Ok(());
    }
    if world.is_some() {
        let keys = std::sync::Arc::new(key_registry(now, false)?);
        let console = |phase2| {
            commands::Commands::new(
                pool.clone(),
                store::Store::new(pool.clone(), store::Config { enabled: true })
                    .with_phase2_allowlist(phase2),
                Some((ring.clone(), signing.1.into())),
                true,
            )
        };
        // delivery-dispositions.md:238 requires the same current phase-2
        // checks as the pinned claim gate, including the owner's advertisement.
        let removed = recovery::post_fresh_replay(
            console(store::Phase2Allowlist::default()),
            keys.clone(),
            work,
            &hash,
        )
        .await?;
        sqlx::query(
            "UPDATE admin_control_agents SET advertised_operations='[]' WHERE agent_id='agent-a'",
        )
        .execute(pool)
        .await?;
        let unadvertised =
            recovery::post_fresh_replay(console(phase2.clone()), keys, work, &hash).await?;
        assert_eq!(
            [removed, unadvertised],
            [axum::http::StatusCode::FORBIDDEN; 2]
        );
        let deliveries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_control_deliveries WHERE logical_request_id=$1 AND mode='replay_only'",
        ).bind(work).fetch_one(pool).await?;
        assert_eq!(deliveries, 0);
        sqlx::query(
            "UPDATE admin_control_agents SET advertised_operations=$1 WHERE agent_id='agent-a'",
        )
        .bind(json!([{"operation":operation,"operation_version":1,"kind":"command"}]))
        .execute(pool)
        .await?;
    } else {
        // The contract permits disclosure of historical account-ban outcomes.
        sqlx::query(
            "UPDATE admin_control_agents SET advertised_operations='[]' WHERE agent_id='agent-a'",
        )
        .execute(pool)
        .await?;
    }
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let (reader, staff) = if world.is_some() {
        assert!(matches!(
            issue(pool, make(reader, &hash), signing, &keys, &phase2, None).await,
            Err(Error::Forbidden)
        ));
        let (reader, confirmation) = recovery::fresh_replay_reader(pool, &mfa, work).await?;
        (reader, Some(confirmation))
    } else {
        (reader, None)
    };
    let id = issue(pool, make(reader, &hash), signing, &keys, &phase2, staff).await?;
    let delivery = dispatch::delivery(pool, "staging", id)
        .await?
        .ok_or(Error::Missing)?;
    let new: Value =
        serde_json::from_slice(delivery.signed_request.as_deref().ok_or(Error::Missing)?)?;
    assert_eq!(new["admin_operation_id"], request["admin_operation_id"]);
    assert_eq!(new["actor"]["admin_id"], request["actor"]["admin_id"]);
    assert_eq!(new["actor"]["permission"], request["actor"]["permission"]);
    assert_eq!(
        new["actor"]["session_ref"],
        commands::session_ref(&renewed_actor_hash)
    );
    let signed_step = timestamp(new["actor"]["step_up_at"].as_str().ok_or(Error::Invalid)?)?;
    let signed_at = timestamp(new["issued_at"].as_str().ok_or(Error::Invalid)?)?;
    assert!((Duration::ZERO..=Duration::minutes(5)).contains(&(signed_at - signed_step)));
    assert_ne!(new["actor"]["step_up_at"], request["actor"]["step_up_at"]);
    if single {
        assert_eq!(new["approvals"], json!([]));
    } else if world.is_some() {
        assert_ne!(new["approvals"], request["approvals"]);
        assert_eq!(new["approvals"][0]["admin_id"], reader.account.to_string());
        assert_eq!(new["approvals"][0]["approved_at"], new["issued_at"]);
        assert_ne!(
            new["approvals"][0]["approval_id"],
            request["approvals"][0]["approval_id"]
        );
    } else {
        assert_eq!(new["approvals"], request["approvals"]);
    }
    assert_ne!(new["request_id"], request["request_id"]);
    assert_ne!(new["nonce"], request["nonce"]);
    assert_eq!(
        effect_command_digest(&new)?,
        effect_command_digest(&request)?
    );
    assert_eq!(delivery.mode, "replay_only");
    assert_eq!(delivery.history_ref.as_deref(), Some(hash.as_str()));
    let binding = super::super::control_http::AgentBinding {
        agent_id: "agent-a".into(),
        identity: oteryn_internal_api::guard::Identity::dns_san("agent-a.staging.test")?,
        allowed_worlds: world.clone().into_iter().collect(),
        allowed_nodes: Vec::new(),
        result_key: None,
    };
    let mut poll = pool.begin().await?;
    shared_fences(&mut poll).await?;
    let session = dispatch::session(&mut poll, &keys.1, "agent-a", 10, true)
        .await?
        .ok_or(Error::Forbidden)?;
    let exact = lookup(
        pool,
        &mut poll,
        &keys.1,
        &session,
        Poll {
            binding: &binding,
            epoch: 10,
            reference: id,
            exact: true,
        },
    )
    .await?
    .ok_or(Error::Missing)?;
    assert!(
        lookup(
            pool,
            &mut poll,
            &keys.1,
            &session,
            Poll {
                binding: &binding,
                epoch: 10,
                reference: id + 1000,
                exact: true
            }
        )
        .await?
        .is_none()
    );
    poll.commit().await?;
    let item: Value = serde_json::from_slice(&exact)?;
    assert_eq!(item["history"]["evidence"], evidence);
    assert_eq!(item["history"]["receipt_base64url"], wire_receipt);
    assert_eq!(item["history"]["grant"]["history_ref"], hash);
    if world.is_none() {
        // Contract line 101 permits disclosure of a historical account-ban outcome.
        assert_eq!(item["request"]["operation"], "sanction.ban.account");
        assert_eq!(item["assignment"]["route"], "global");
        return Ok(());
    }
    sqlx::query(
        "UPDATE admin_control_deliveries SET outcome='historical_replay' WHERE dispatch_ref=$1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    let mut poll = pool.begin().await?;
    assert_eq!(
        lookup(
            pool,
            &mut poll,
            &keys.1,
            &session,
            Poll {
                binding: &binding,
                epoch: 10,
                reference: id,
                exact: true
            }
        )
        .await?,
        Some(exact)
    );
    assert!(
        lookup(
            pool,
            &mut poll,
            &keys.1,
            &session,
            Poll {
                binding: &binding,
                epoch: 10,
                reference: id,
                exact: false
            }
        )
        .await?
        .is_none()
    );
    poll.commit().await?;
    assert!(matches!(
        issue(pool, make(actor, &hash), signing, &keys, &phase2, None).await,
        Err(Error::Forbidden)
    ));
    // Contract line 116 allows ordinary polling to disclose eligible replay bundles.
    let mut earlier = evidence.clone();
    earlier["signer_key_id"] = json!("secondary-control");
    sign(&mut earlier, 0x45)?;
    attest(
        pool,
        &keys,
        "staging",
        &serde_json::from_value(earlier.clone())?,
        &wire_receipt,
    )
    .await?;
    let earlier_hash = dispatch::fingerprint(&bytes(&earlier)?);
    confirm_history(&earlier_hash).await?;
    let (earlier_reader, earlier_approval) =
        recovery::fresh_replay_reader(pool, &mfa, work).await?;
    let earlier_ref = issue(
        pool,
        make(earlier_reader, &earlier_hash),
        signing,
        &keys,
        &phase2,
        Some(earlier_approval),
    )
    .await?;
    let (reader, approval) = recovery::fresh_replay_reader(pool, &mfa, work).await?;
    confirm_history(&hash).await?;
    let continuation_ref = issue(
        pool,
        make(reader, &hash),
        signing,
        &keys,
        &phase2,
        Some(approval),
    )
    .await?;
    assert!(earlier_ref < continuation_ref);
    {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use oteryn_internal_api::guard::VerifiedClient;
        use tower::ServiceExt;
        let app = super::super::control_http::router_with_dispatch(
            pool.clone(),
            true,
            vec![binding.clone()],
            store::Phase2Allowlist::default(),
            Some(std::sync::Arc::new(key_registry(now, true)?.1)),
        )?;
        let mut poll = Request::post("/internal/v1/admin-control/channel")
            .header("content-type", "application/json")
            .header(dispatch::HEADER, dispatch::CONTRACT)
            .body(Body::from(
                json!({"agent_id":"agent-a","owner_epoch":10,"wait_seconds":0,"limit":1})
                    .to_string(),
            ))?;
        poll.extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(
                binding.identity.clone(),
            ));
        poll.extensions_mut().insert(
            super::super::control_http::VerifiedAgent::from_verified_certificate_cn(
                "oteryn-admin-agent/agent-a",
            )
            .map_err(|_| Error::Forbidden)?,
        );
        stale_channel_contact(pool, "agent-a").await?;
        let response = app.oneshot(poll).await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let batch: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await?)?;
        assert_eq!(
            batch[0]["assignment"]["dispatch_ref"],
            continuation_ref.to_string()
        );
        assert_live_channel_contact(pool, "agent-a").await?;
    }
    let continuation_assignment = dispatch::delivery(pool, "staging", continuation_ref)
        .await?
        .ok_or(Error::Missing)?;
    sqlx::query(
        "UPDATE admin_control_route_owners SET agent_id='agent-b',owner_epoch=11
         WHERE environment='staging' AND route=$1",
    )
    .bind(&route)
    .execute(pool)
    .await?;
    let mut successor = binding.clone();
    successor.agent_id = "agent-b".into();
    let successor_poll = || Poll {
        binding: &successor,
        epoch: 11,
        reference: continuation_ref,
        exact: true,
    };
    let mut poll = pool.begin().await?;
    assert!(
        lookup(pool, &mut poll, &keys.1, &session, successor_poll())
            .await?
            .is_none()
    );
    poll.commit().await?;
    let mut continuation = json!({
        "contract":"oteryn.admin-ingress-continuation.v1",
        "dispatch_ref":continuation_ref.to_string(),
        "request_fingerprint":continuation_assignment.request_fingerprint,
        "history_ref":hash, "route":route,
        "original_agent_id":"agent-a","original_owner_epoch":10,
        "publisher_agent_id":"agent-b","publishing_epoch":11,"admission_generation":1,
        "attested_at":signing_time(now)?,"signer_key_id":"fixture-control","signature":"",
    });
    sign(&mut continuation, 0x44)?;
    let identity = oteryn_internal_api::guard::Identity::dns_san("game-control.staging.test")?;
    let control = recovery::Control {
        pool: pool.clone(),
        identities: std::sync::Arc::new(oteryn_internal_api::guard::IdentityMap::new(vec![
            oteryn_internal_api::guard::Binding {
                identity: identity.clone(),
                group: "staging".into(),
            },
        ])?),
        keys: std::sync::Arc::new(key_registry(now, false)?),
        disclosure: None,
    };
    let statement = serde_json::from_value(continuation.clone())?;
    super::super::bridge::continue_ingress(&control, "staging", &statement).await?;
    let mut poll = pool.begin().await?;
    let staged: Value = serde_json::from_slice(
        &lookup(pool, &mut poll, &keys.1, &session, successor_poll())
            .await?
            .ok_or(Error::Missing)?,
    )?;
    assert_eq!(staged["assignment"]["agent_id"], "agent-a");
    assert_eq!(staged["assignment"]["owner_epoch"], 10);
    assert_eq!(staged["history"]["evidence"], evidence);
    assert!(
        lookup(
            pool,
            &mut poll,
            &keys.1,
            &session,
            Poll {
                exact: false,
                ..successor_poll()
            },
        )
        .await?
        .is_none()
    );
    poll.commit().await?;
    let frame_grants: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM admin_control_publisher_grants WHERE dispatch_ref=$1",
    )
    .bind(continuation_ref)
    .fetch_one(pool)
    .await?;
    assert_eq!(frame_grants, 0);
    // Contract lines 123 and 166 require a separate frame-bound grant after staging.
    let mut frame = fixture["frame"].clone();
    frame["dispatch_ref"] = json!(continuation_ref.to_string());
    frame["request_id"] = json!(continuation_assignment.delivery_id);
    frame["request_fingerprint"] = json!(continuation_assignment.request_fingerprint);
    frame["recorded_at"] = json!(signing_time(now)?);
    frame["payload"] = json!({"evidence":evidence,"receipt_base64url":wire_receipt});
    let mut recovery = json!({
        "contract":"oteryn.admin-disposition-recovery.v1",
        "dispatch_ref":continuation_ref.to_string(),
        "request_fingerprint":continuation_assignment.request_fingerprint,
        "route":route,"disposition_id":frame["disposition_id"],
        "body_sha256":dispatch::fingerprint(&bytes(&frame)?),
        "attested_at":signing_time(now)?,"signer_key_id":"fixture-control","signature":"",
    });
    sign(&mut recovery, 0x44)?;
    let submit = |router: axum::Router, body: Value| {
        let identity = identity.clone();
        async move {
            use axum::{
                body::{Body, to_bytes},
                http::Request,
            };
            use tower::ServiceExt;
            let mut request = Request::post("/internal/v1/admin-control/delivery-evidence")
                .header("content-type", "application/json")
                .body(Body::from(bytes(&body)?))?;
            request.extensions_mut().insert(
                oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(identity),
            );
            let response = router.oneshot(request).await?;
            let status = response.status();
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
            Ok::<_, Box<dyn std::error::Error>>((status.as_u16(), body))
        }
    };
    let router = recovery::evidence_router(control);
    assert_eq!(
        submit(
            router.clone(),
            json!({"kind":"continue_ingress","ingress":continuation})
        )
        .await?,
        (200, json!({"status":"recorded"}))
    );
    let mut successor_http_binding = successor.clone();
    successor_http_binding.identity =
        oteryn_internal_api::guard::Identity::san("urn:test:agent-b")?;
    let successor_key = SigningKey::from_bytes(&[0x33; 32]);
    sqlx::query(
        "INSERT INTO admin_control_agents
        (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
        VALUES ('agent-b','fixture',decode(repeat('00',32),'hex'),'[]',$1,'{}',11)",
    )
    .bind(world.clone().into_iter().collect::<Vec<_>>())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO admin_control_dispatch_sessions
         VALUES ('staging','agent-b',11,'oteryn.admin-dispatch.v1',true,'fixture-successor',$1,1)",
    )
    .bind(successor_key.verifying_key().as_bytes().as_slice())
    .execute(pool)
    .await?;
    let successor_app = super::super::control_http::router_with_dispatch(
        pool.clone(),
        true,
        vec![successor_http_binding.clone()],
        store::Phase2Allowlist::default(),
        Some(std::sync::Arc::new(key_registry(now, false)?.1)),
    )?;
    let send_successor = |endpoint: &'static str,
                          body: Vec<u8>,
                          name: &'static str,
                          value: String| {
        let identity = successor_http_binding.identity.clone();
        let app = successor_app.clone();
        async move {
            use axum::{
                body::{Body, to_bytes},
                http::Request,
            };
            use tower::ServiceExt;
            let mut request = Request::post(format!("/internal/v1/admin-control/{endpoint}"))
                .header("content-type", "application/json")
                .header(dispatch::HEADER, dispatch::CONTRACT)
                .header(name, value)
                .body(Body::from(body))?;
            request.extensions_mut().insert(
                oteryn_internal_api::guard::VerifiedClient::from_verified_tls13_http11(identity),
            );
            request.extensions_mut().insert(
                super::super::control_http::VerifiedAgent::from_verified_certificate_cn(
                    "oteryn-admin-agent/agent-b",
                )
                .map_err(|_| Error::Forbidden)?,
            );
            let response = app.oneshot(request).await?;
            let status = response.status().as_u16();
            Ok::<_, Box<dyn std::error::Error>>((
                status,
                to_bytes(response.into_body(), 1024 * 1024).await?,
            ))
        }
    };
    let channel_request = bytes(&json!({
        "agent_id":"agent-b", "owner_epoch":11, "wait_seconds":0, "limit":1,
    }))?;
    let poll_over_http = || {
        send_successor(
            "channel",
            channel_request.clone(),
            HEADER,
            continuation_ref.to_string(),
        )
    };
    stale_channel_contact(pool, "agent-b").await?;
    let (status, body) = poll_over_http().await?;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_slice::<Value>(&body)?, json!([staged]));
    assert_live_channel_contact(pool, "agent-b").await?;
    let exchange = json!({"kind":"recover_disposition","recovery":recovery,
                          "publisher_agent_id":"agent-b","publishing_epoch":11});
    assert_eq!(
        submit(router.clone(), exchange.clone()).await?,
        (200, json!({"status":"recorded"}))
    );
    let mut proof = json!({
        "contract":"oteryn.admin-publication.v1","purpose":"disposition",
        "dispatch_ref":continuation_ref.to_string(),"route":route,
        "request_fingerprint":continuation_assignment.request_fingerprint,
        "body_sha256":exchange["recovery"]["body_sha256"], "publisher_agent_id":"agent-b",
        "publishing_epoch":11,"signature":"",
    });
    sign(&mut proof, 0x33)?;
    let encoded_proof = URL_SAFE_NO_PAD.encode(bytes(&proof)?);
    let frame_bytes = bytes(&frame)?;
    let publish = || {
        send_successor(
            "delivery-dispositions",
            frame_bytes.clone(),
            "oteryn-admin-publication",
            encoded_proof.clone(),
        )
    };
    let (status, ack) = publish().await?;
    assert_eq!(status, 200);
    assert_eq!(publish().await?, (status, ack));
    let (status, resumed) = poll_over_http().await?;
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_slice::<Value>(&resumed)?, json!([staged]));
    let expiry_matches: bool = sqlx::query_scalar(
        "SELECT p.expires_at=g.expires_at FROM admin_control_publisher_grants p
         JOIN admin_control_replay_grants g USING (environment,dispatch_ref) WHERE p.dispatch_ref=$1",
    ).bind(continuation_ref).fetch_one(pool).await?;
    assert!(expiry_matches);
    sqlx::query("DELETE FROM admin_control_ingress_continuations WHERE dispatch_ref=$1")
        .bind(continuation_ref)
        .execute(pool)
        .await?;
    let mut poll = pool.begin().await?;
    assert!(
        lookup(pool, &mut poll, &keys.1, &session, successor_poll())
            .await?
            .is_some()
    );
    poll.commit().await?;
    assert_eq!(
        submit(router.clone(), exchange.clone()).await?,
        (200, json!({"status":"recorded"}))
    );
    // A just-expired session is still present. Hold its row as an expiry
    // transaction would, then let the exact poll reach its durable-session check.
    let session_hash: Vec<u8> = sqlx::query_scalar(
        "UPDATE web_sessions s SET idle_expires_at=clock_timestamp()
         FROM admin_control_replay_grants g WHERE g.session_hash=s.id_hash AND g.dispatch_ref=$1
         RETURNING s.id_hash",
    )
    .bind(continuation_ref)
    .fetch_one(pool)
    .await?;
    let mut expiry = pool.begin().await?;
    sqlx::query("SELECT id_hash FROM web_sessions WHERE id_hash=$1 FOR UPDATE")
        .bind(&session_hash)
        .fetch_one(&mut *expiry)
        .await?;
    let expiry_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *expiry)
        .await?;
    let mut channel = std::pin::pin!(poll_over_http());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            tokio::select! {
                response = &mut channel => {
                    return Err(format!("exact poll finished before reaching the session lock: {}", response?.0).into());
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
            }
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *expiry)
                .await?;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                  WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT s.id_hash FROM web_sessions%')",
            )
            .bind(expiry_pid)
            .fetch_one(&mut *expiry)
            .await?;
            if waiting {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
        }
    })
    .await.map_err(|_| "exact poll did not wait for the expired session")??;
    // With the old order the waiting poll retained this grant and the
    // session revocation trigger could not invalidate it.
    sqlx::query("SELECT dispatch_ref FROM admin_control_replay_grants WHERE dispatch_ref=$1 FOR UPDATE NOWAIT")
        .bind(continuation_ref)
        .fetch_one(&mut *expiry)
        .await?;
    let cleanup = oteryn_web::session::SessionCleanup { pool: pool.clone() };
    let mut cleanup = std::pin::pin!(cleanup.clean());
    // The poll holds shared ingress while it waits for the session row.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            tokio::select! {
                result = &mut cleanup => {
                    result?;
                    return Err("session cleanup bypassed the ingress fence".into());
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
            }
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *expiry)
                .await?;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT FROM pg_stat_activity
                 WHERE wait_event='advisory' AND query=$1 AND cardinality(pg_blocking_pids(pid))>0)",
            )
            .bind("SELECT pg_advisory_xact_lock(hashtextextended('admin-control-http',0))")
            .fetch_one(&mut *expiry)
            .await?;
            if waiting {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
        }
    })
    .await.map_err(|_| "session cleanup did not wait for ingress")??;
    expiry.commit().await?;
    let (response, deleted) = tokio::join!(channel, cleanup);
    let (status, body) = response?;
    assert_eq!(status, 200);
    assert_eq!(body.as_ref(), b"[]");
    deleted?;
    let revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM admin_control_replay_grants WHERE dispatch_ref=$1",
    )
    .bind(continuation_ref)
    .fetch_one(pool)
    .await?;
    assert!(revoked);
    sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
        .bind(reader.account)
        .execute(pool)
        .await?;
    assert_eq!(
        submit(router.clone(), exchange.clone()).await?,
        (
            403,
            json!({"error":{"code":"ADM_FORBIDDEN","retryable":false}})
        )
    );
    assert_eq!(poll_over_http().await?.1.as_ref(), b"[]");
    assert_eq!(publish().await?.0, 403);
    let mut poll = pool.begin().await?;
    assert!(
        lookup(pool, &mut poll, &keys.1, &session, successor_poll())
            .await?
            .is_none()
    );
    poll.commit().await?;
    sqlx::query("UPDATE admin_control_route_owners SET owner_epoch=12 WHERE route=$1")
        .bind(&route)
        .execute(pool)
        .await?;
    // Contract lines 213 and 225 require positive evidence of visible supersession.
    assert_eq!(
        submit(router.clone(), exchange).await?,
        (
            409,
            json!({"error":{"code":"ADM_AGENT_SUPERSEDED","retryable":false}})
        )
    );
    // Contract line 221 covers an attested receipt body whose hash does not verify.
    let mut bad_hash = evidence.clone();
    bad_hash["receipt_sha256"] = json!(dispatch::fingerprint(b"wrong receipt"));
    sign(&mut bad_hash, 0x44)?;
    assert_eq!(
        submit(
            router.clone(),
            json!({"kind":"attest_receipt","evidence":bad_hash,
                                           "receipt_base64url":wire_receipt})
        )
        .await?,
        (
            403,
            json!({"error":{"code":"ADM_BAD_SIGNATURE","retryable":false}})
        )
    );
    let mut unqualified = request.clone();
    unqualified["operation"] = json!("world.unqualified");
    sign(&mut unqualified, 0x11)?;
    sqlx::query("UPDATE admin_control_requests SET operation='world.unqualified',canonical_envelope=$2,signature=$3 WHERE request_id=$1")
        .bind(work).bind(signer::adm_x1_signing_bytes(&unqualified)?)
        .bind(URL_SAFE_NO_PAD.decode(unqualified["signature"].as_str().ok_or(Error::Invalid)?)?)
        .execute(pool).await?;
    let unqualified_bytes = bytes(&unqualified)?;
    sqlx::query(
        "INSERT INTO admin_control_deliveries (environment,delivery_id,logical_request_id,admin_operation_id,
         signed_request,request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,delivered_event_id)
         SELECT 'staging',$1,$1,$1,$2,$3,'execute',$4,'agent-a',10,1,id FROM audit_log
         WHERE request_id=$1 AND action='admin.control.transition'",
    ).bind(work).bind(&unqualified_bytes).bind(dispatch::fingerprint(&unqualified_bytes))
        .bind(&route).execute(pool).await?;
    let mut unqualified_evidence = evidence.clone();
    unqualified_evidence["original_request_fingerprint"] =
        json!(dispatch::fingerprint(&bytes(&unqualified)?));
    unqualified_evidence["intent_digest"] = json!(effect_command_digest(&unqualified)?);
    sign(&mut unqualified_evidence, 0x44)?;
    // Contract line 219 covers operations outside the qualified catalogue.
    assert_eq!(
        submit(
            router,
            json!({"kind":"attest_receipt","evidence":unqualified_evidence,
                                    "receipt_base64url":wire_receipt})
        )
        .await?,
        (
            400,
            json!({"error":{"code":"ADM_UNKNOWN_OPERATION","retryable":false}})
        )
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_requests")
        .fetch_one(pool)
        .await?;
    assert_eq!(count, 1);
    Ok(())
}
