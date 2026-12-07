use super::*;
use time::macros::datetime;

#[test]
fn gpo0_recovery_clock_window_is_inclusive() {
    let now = datetime!(2026-11-05 12:00:10 UTC);
    assert!(fresh(now, now - Duration::seconds(300)));
    assert!(fresh(now, now + Duration::seconds(30)));
    assert!(!fresh(
        now,
        now - Duration::seconds(300) - Duration::microseconds(1)
    ));
    assert!(!fresh(
        now,
        now + Duration::seconds(30) + Duration::microseconds(1)
    ));
}

#[test]
fn gpo0_recovery_reference_and_time_are_canonical() -> Result<(), Error> {
    assert_eq!(reference("701")?, 701);
    for invalid in ["0701", "+701", "-1", "0", "9223372036854775808"] {
        assert!(reference(invalid).is_err(), "{invalid}");
    }
    assert!(timestamp("2026-11-05T12:00:10Z").is_ok());
    assert!(timestamp("2026-11-05T12:00:10.0Z").is_err());
    assert!(timestamp("2026-11-05T12:00:10+00:00").is_err());
    Ok(())
}

#[tokio::test]
async fn gpo0_recovery_flag_off_uses_contract_errors() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let pool = PgPool::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    let router = super::super::control_http::configured_router(pool)?;
    let mut responses = Vec::new();
    for endpoint in ["results", "delivery-evidence", "delivery-dispositions"] {
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/internal/v1/admin-control/{endpoint}"))
                    .body(Body::from("malformed"))?,
            )
            .await?;
        responses.push((
            response.status(),
            response.headers().clone(),
            to_bytes(response.into_body(), 1024).await?,
        ));
    }
    assert_eq!(responses[0].0, StatusCode::NOT_FOUND);
    assert!(responses[0].2.is_empty());
    // Contract lines 213 and 223 require a JSON error on both new routes.
    for (status, headers, body) in &responses[1..] {
        assert_eq!(*status, StatusCode::NOT_FOUND);
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(
            body.as_ref(),
            br#"{"error":{"code":"ADM_CONTROL_MISSING","retryable":false}}"#
        );
    }
    Ok(())
}

fn keys(
    now: OffsetDateTime,
    retired: Option<i64>,
    revoked: Option<i64>,
) -> Result<Keys, ConfigError> {
    let seconds = now.unix_timestamp();
    Keys::parse(
        &json!([{
            "environment":"staging","key_id":"fixture-control","purpose":"control_evidence",
            "agent_id":null,"epochs":[],
            "public_key":"11l5O7wTooGagnx2rbb7qKSa7gB_SfLQmS2ZuCWtLEg",
            "not_before":seconds - 600,"not_after":seconds + 600,
            "retired_at":retired,"revoked_at":revoked
        }])
        .to_string(),
    )
}

#[test]
fn gpo0_recovery_pinned_signature_and_refusals() -> Result<(), Box<dyn std::error::Error>> {
    let mut statement: RecoveryStatement =
        serde_json::from_str(include_str!("fixtures/recovery-statement.json"))?;
    let (reference, _, at) = statement.validate()?;
    assert_eq!(reference, 701);
    let registry = keys(at, None, None)?;
    let verify = |registry: &Keys, statement: &RecoveryStatement, env, now| {
        registry.verify(
            statement,
            env,
            &statement.signer_key_id,
            &statement.signature,
            at,
            now,
        )
    };
    verify(&registry, &statement, "staging", at)?;
    assert!(matches!(
        verify(&registry, &statement, "test", at),
        Err(Error::Untrusted)
    ));
    let retired = keys(at, Some(at.unix_timestamp() + 1), None)?;
    verify(&retired, &statement, "staging", at + Duration::days(29))?;
    assert!(matches!(
        verify(
            &retired,
            &statement,
            "staging",
            at + Duration::days(30) + Duration::seconds(1)
        ),
        Err(Error::Untrusted)
    ));
    let revoked = keys(at, None, Some(at.unix_timestamp()))?;
    assert!(matches!(
        verify(&revoked, &statement, "staging", at),
        Err(Error::Untrusted)
    ));
    statement.body_sha256 = dispatch::fingerprint(b"changed body");
    assert!(matches!(
        verify(&registry, &statement, "staging", at),
        Err(Error::BadSignature)
    ));
    statement.dispatch_ref = "0701".into();
    assert!(matches!(statement.validate(), Err(Error::Invalid)));
    Ok(())
}

#[test]
fn gpo0_recovery_pinned_world_frame_is_canonical() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = include_str!("fixtures/world-replay-frame.json")
        .trim_end()
        .as_bytes();
    let frame: Value = serde_json::from_slice(bytes)?;
    assert_eq!(canonical::encode_wire(&frame)?, bytes);
    assert_eq!(
        dispatch::fingerprint(bytes),
        "jzBj70k_ka9_FC1saqkgqwgjFhvJ_LGMuN-IQOY2UXw"
    );
    let evidence = canonical::encode_wire(&frame["payload"]["evidence"])?;
    assert_eq!(
        dispatch::fingerprint(&evidence),
        "soLWacgvCVaGTEpuZjiTPd_maWKi499KD6Z_Bwn-Xbw"
    );
    let receipt = URL_SAFE_NO_PAD.decode(
        frame["payload"]["receipt_base64url"]
            .as_str()
            .ok_or(Error::Invalid)?,
    )?;
    assert_eq!(
        dispatch::fingerprint(&receipt),
        "QRs0Z1LwqTKoAPjU29_XgjxSzNBHWHA_dzB99uKdjwY"
    );
    Ok(())
}

#[tokio::test]
async fn gpo0_recovery_exchange_postgres() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::Digest;
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    let database = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let schema = format!("recovery_{}", Uuid::now_v7().simple());
    let root = PgPool::connect(&database).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = PgPoolOptions::new()
        .after_connect({
            let schema = schema.clone();
            move |connection, _| {
                let query = sqlx::AssertSqlSafe(format!("SET search_path TO {schema}"));
                Box::pin(async move {
                    sqlx::query(query).execute(connection).await?;
                    Ok(())
                })
            }
        })
        .connect(&database)
        .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        sqlx::query("INSERT INTO admin_control_admission VALUES ('staging',1,true,false)")
            .execute(&pool).await?;
        sqlx::query("INSERT INTO admin_control_route_owners VALUES ('staging','global','agent-b',11)")
            .execute(&pool).await?;
        sqlx::query("INSERT INTO admin_control_agents
            (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
            VALUES ('agent-a','fixture',decode(repeat('00',32),'hex'),'[]','{}','{}',10)")
            .execute(&pool).await?;

        let id = Uuid::now_v7();
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/admin-control-v1/vectors/valid.json"
        ))?;
        let mut signed = fixture["request"].clone();
        signed["request_id"] = json!(id);
        signed["admin_operation_id"] = json!(id);
        signed["actor"]["admin_id"] = json!(id);
        let unsigned = signer::adm_x1_signing_bytes(&signed)?;
        let platform_signature = SigningKey::from_bytes(&[0x11; 32]).sign(&unsigned).to_bytes();
        signed["signature"] = json!(URL_SAFE_NO_PAD.encode(platform_signature));
        let signed_bytes = canonical::encode_wire(&signed)?;
        sqlx::query("INSERT INTO admin_control_requests
            (request_id,admin_operation_id,operation,operation_version,kind,target,params,params_digest,dry_run,
             risk_class,actor,reason,approvals,issued_at,expires_at,nonce,signer_key_id,canonical_envelope,signature,
             status, agent_id, delivered_at)
            VALUES ($1,$1,'admin.policy.get',1,'query',$2,'{}',$3,false,
             'R0',$1,'{}','[]',$4,$5,$6,'platform-admin-signer-1',$7,$8,
             'expired','agent-a',$4)")
            .bind(id).bind(&signed["target"]).bind(sha2::Sha256::digest(b"{}").to_vec())
            .bind(timestamp(signed["issued_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(timestamp(signed["expires_at"].as_str().ok_or(Error::Invalid)?)?)
            .bind(URL_SAFE_NO_PAD.decode(signed["nonce"].as_str().ok_or(Error::Invalid)?)?)
            .bind(unsigned).bind(platform_signature.as_slice()).execute(&pool).await?;
        let delivered = "INSERT INTO audit_log (action,target,before,after,request_id)
            VALUES ('admin.control.transition',$1,'{\"status\":\"queued\"}',
            '{\"status\":\"delivered\",\"owner_epoch\":10}',$2) RETURNING id";
        let event: Uuid = sqlx::query_scalar(delivered)
            .bind(id.to_string()).bind(id).fetch_one(&pool).await?;
        let fingerprint = dispatch::fingerprint(&signed_bytes);
        let identity = Identity::dns_san("game-control.staging.test")?;
        let now = OffsetDateTime::now_utc();
        let router = evidence_router(Control {
            pool: pool.clone(),
            identities: Arc::new(IdentityMap::new(vec![Binding {
                identity: identity.clone(), group: "staging".into()
            }])?),
            keys: Arc::new(keys(now, None, None)?),
            bare: None,
            disclosure: None,
        });
        let mut statement: RecoveryStatement =
            serde_json::from_str(include_str!("fixtures/recovery-statement.json"))?;
        statement.request_fingerprint = fingerprint;
        statement.attested_at = now.replace_nanosecond(0)?.format(&Rfc3339)?;
        let sign = |statement: &mut RecoveryStatement| -> Result<(), signer::Error> {
            statement.signature = URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[0x44; 32])
                .sign(&signer::adm_x1_signing_bytes(statement)?).to_bytes());
            Ok(())
        };
        sign(&mut statement)?;
        let submit = |body: Value, peer: Option<Identity>| {
            let router = router.clone();
            async move {
                let mut request = Request::post(PATH).header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?;
                if let Some(peer) = peer {
                    request.extensions_mut().insert(VerifiedClient::from_verified_tls13_http11(peer));
                }
                Ok::<_, Box<dyn std::error::Error>>(router.oneshot(request).await?)
            }
        };
        let mut install = json!({
            "kind":"confirm_install",
            "install":{
                "contract":"oteryn.admin-install-confirmation.v1",
                "environment":"staging","authority_revision":1,"admission_generation":1,
                "attested_at":statement.attested_at,"signer_key_id":"fixture-control","signature":""
            }
        });
        install["install"]["signature"] = json!(URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[0x44; 32])
            .sign(&signer::adm_x1_signing_bytes(&install["install"])?).to_bytes()));
        let mut wrong_revision = install.clone();
        wrong_revision["install"]["authority_revision"] = json!(0);
        assert_eq!(submit(wrong_revision, Some(identity.clone())).await?.status(), StatusCode::BAD_REQUEST);
        assert_eq!(submit(install.clone(), None).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(submit(install.clone(), Some(identity.clone())).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let lookup = json!({"kind":"lookup_bare_issuance","original_request_id":id});
        let located = submit(lookup.clone(), Some(identity.clone())).await?;
        assert_eq!(located.status(), StatusCode::OK);
        let response: Value = serde_json::from_slice(&to_bytes(located.into_body(), 10000).await?)?;
        assert_eq!(response, json!({
            "request":signed,"delivered_event_id":event,
            "original_agent_id":"agent-a","original_owner_epoch":10
        }));
        let invalid = json!({"kind":"lookup_bare_issuance","original_request_id":"not-an-id"});
        assert_eq!(submit(invalid, Some(identity.clone())).await?.status(), StatusCode::BAD_REQUEST);
        let missing = json!({"kind":"lookup_bare_issuance","original_request_id":Uuid::now_v7()});
        assert_eq!(submit(missing, Some(identity.clone())).await?.status(), StatusCode::NOT_FOUND);
        let _: Uuid = sqlx::query_scalar(delivered)
            .bind(id.to_string()).bind(id).fetch_one(&pool).await?;
        assert_eq!(submit(lookup.clone(), Some(identity.clone())).await?.status(), StatusCode::NOT_FOUND);
        let unresolved: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_publisher_grants")
            .fetch_one(&pool).await?;
        assert_eq!(unresolved, 0);
        sqlx::query("INSERT INTO admin_control_deliveries
            (environment,dispatch_ref,delivery_id,logical_request_id,admin_operation_id,signed_request,
             request_fingerprint,mode,route,agent_id,owner_epoch,admission_generation,delivered_event_id)
            VALUES ('staging',701,$1,$1,$1,$2,$3,'execute','global','agent-a',10,1,$4)")
            .bind(id).bind(&signed_bytes).bind(&statement.request_fingerprint).bind(event).execute(&pool).await?;
        assert_eq!(submit(lookup, Some(identity.clone())).await?.status(), StatusCode::NOT_FOUND);
        assert_eq!(submit(install.clone(), Some(identity.clone())).await?.status(), StatusCode::OK);
        assert_eq!(submit(install, Some(identity.clone())).await?.status(), StatusCode::OK);
        let confirmed: bool = sqlx::query_scalar(
            "SELECT activation_confirmed FROM admin_control_admission WHERE environment='staging'"
        ).fetch_one(&pool).await?;
        assert!(confirmed);
        let request = |statement: &RecoveryStatement, epoch| json!({
            "kind":"recover_disposition","recovery":statement,
            "publisher_agent_id":"agent-b","publishing_epoch":epoch
        });
        assert_eq!(submit(request(&statement, 11), None).await?.status(), StatusCode::FORBIDDEN);
        let agent_peer = Identity::dns_san("agent-b.staging.test")?;
        assert_eq!(submit(request(&statement, 11), Some(agent_peer)).await?.status(), StatusCode::FORBIDDEN);
        assert_eq!(submit(request(&statement, 10), Some(identity.clone())).await?.status(), StatusCode::NOT_FOUND);
        assert_eq!(submit(request(&statement, dispatch::MAX_EPOCH + 1), Some(identity.clone())).await?.status(), StatusCode::BAD_REQUEST);
        let mut extra = request(&statement, 11);
        extra["authorization_id"] = json!(Uuid::now_v7());
        assert_eq!(submit(extra, Some(identity.clone())).await?.status(), StatusCode::BAD_REQUEST);
        let stale = now - Duration::seconds(301);
        statement.attested_at = stale.replace_nanosecond(0)?.format(&Rfc3339)?;
        sign(&mut statement)?;
        assert_eq!(submit(request(&statement, 11), Some(identity.clone())).await?.status(), StatusCode::BAD_REQUEST);
        statement.attested_at = (now + Duration::seconds(20)).replace_nanosecond(0)?.format(&Rfc3339)?;
        sign(&mut statement)?;
        let accepted = submit(request(&statement, 11), Some(identity.clone())).await?;
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(to_bytes(accepted.into_body(), 1000).await?.as_ref(), br#"{"status":"recorded"}"#);
        let first_expiry: OffsetDateTime = sqlx::query_scalar(
            "SELECT expires_at FROM admin_control_publisher_grants WHERE dispatch_ref=701"
        ).fetch_one(&pool).await?;
        assert!(first_expiry - now < Duration::seconds(302));
        assert_eq!(submit(request(&statement, 11), Some(identity.clone())).await?.status(), StatusCode::OK);
        let second_expiry: OffsetDateTime = sqlx::query_scalar(
            "SELECT expires_at FROM admin_control_publisher_grants WHERE dispatch_ref=701"
        ).fetch_one(&pool).await?;
        assert_eq!(first_expiry, second_expiry);
        let mut tx = pool.begin().await?;
        let delivery = lock_dispatch(&mut tx, "staging", 701).await?;
        let (_, disposition_id, _) = statement.validate()?;
        let mut publisher = FramePublisher {
            disposition_id,
            body_sha256: &statement.body_sha256,
            agent_id: "agent-b",
            epoch: 11,
        };
        let live_keys = keys(now, None, None)?;
        assert!(publisher_grant_is_current(&pool, &mut tx, &delivery, &publisher, None, &live_keys).await?);
        let changed_hash = dispatch::fingerprint(b"changed");
        publisher.body_sha256 = &changed_hash;
        assert!(!publisher_grant_is_current(&pool, &mut tx, &delivery, &publisher, None, &live_keys).await?);
        publisher.body_sha256 = &statement.body_sha256;
        publisher.epoch = 10;
        assert!(!publisher_grant_is_current(&pool, &mut tx, &delivery, &publisher, None, &live_keys).await?);
        publisher.epoch = 11;
        let revoked = keys(now, None, Some(now.unix_timestamp()))?;
        assert!(matches!(
            publisher_grant_is_current(&pool, &mut tx, &delivery, &publisher, None, &revoked).await,
            Err(Error::Untrusted)
        ));
        tx.commit().await?;
        statement.body_sha256 = dispatch::fingerprint(b"changed");
        sign(&mut statement)?;
        assert_eq!(submit(request(&statement, 11), Some(identity)).await?.status(), StatusCode::UNPROCESSABLE_ENTITY);
        Ok::<_, Box<dyn std::error::Error>>(())
    }.await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}
