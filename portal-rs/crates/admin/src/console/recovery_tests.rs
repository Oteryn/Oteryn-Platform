use super::*;
use crate::control::{canonical, dispatch, recovery::authorization::tests::database, store};
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header},
    middleware,
};
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn commands(pool: PgPool) -> Result<commands::Commands, store::Error> {
    let store = store::Store::new(pool.clone(), store::Config { enabled: true })
        .with_phase2_allowlist(store::Phase2Allowlist::new(vec!["world.save_now".into()])?);
    Ok(commands::Commands::new(pool, store, None, true))
}

fn request(id: Uuid, cookie: &str, form: String) -> Result<Request<Body>, axum::http::Error> {
    Request::post(format!("/console/commands/{id}/authorize-recovery"))
        .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("sec-fetch-site", "same-origin")
        .body(Body::from(form))
}

#[tokio::test]
async fn gpo0_recovery_disabled_matches_unregistered_action_byte_for_byte() -> TestResult {
    let pool = PgPool::connect_lazy("postgres://127.0.0.1/unused")?;
    let state = commands(pool)?;
    let id = Uuid::now_v7();
    let off = action_routes(state, false, None)
        .oneshot(request(id, "", String::new())?)
        .await?;
    let baseline = Router::new()
        .oneshot(request(id, "", String::new())?)
        .await?;
    assert_eq!(off.status(), StatusCode::NOT_FOUND);
    assert_eq!(off.status(), baseline.status());
    assert_eq!(off.headers(), baseline.headers());
    assert_eq!(
        to_bytes(off.into_body(), 4096).await?,
        to_bytes(baseline.into_body(), 4096).await?
    );
    Ok(())
}

const PASSWORD: &str = "test operator passphrase";
const SECRET: [u8; 20] = [42; 20];

async fn account(
    pool: &PgPool,
    mfa: &Mfa,
    cookie: &str,
    csrf: &str,
) -> Result<(rbac::CheckContext, Uuid), Box<dyn std::error::Error>> {
    let admin = Uuid::now_v7();
    let password = oteryn_identity::password::hash(PASSWORD)?;
    sqlx::query(
        "INSERT INTO accounts(id,email,email_verified_at,password_hash,status,locale)
                 VALUES($1,$1::uuid::text || '@example.test',now(),$2,'active','en')",
    )
    .bind(admin)
    .bind(&password)
    .execute(pool)
    .await?;
    mfa.enroll_with_secret(admin, PASSWORD, SECRET)
        .await?
        .ok_or("TOTP enrollment")?;
    let grant = format!("ops-fixture-session-mfa-grant-{admin}");
    let session_hash: [u8; 32] = Sha256::digest(cookie).into();
    let grant_hash: [u8; 32] = Sha256::digest(&grant).into();
    sqlx::query(
        "WITH enrollment AS (
             UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1 RETURNING generation
         )
         INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT $2,$1,generation,sha256(convert_to($3,'UTF8')),'grant',now()+interval '1 hour'
         FROM enrollment",
    ).bind(admin).bind(grant_hash.as_slice()).bind(password).execute(pool).await?;
    let session_id = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,data,authorization_generation,sudo_until)
         SELECT $1,id,now()+interval '10 minutes',now()+interval '3 minutes','recovery test',$2,
           jsonb_build_object('mfa_grant',$3::text),native_security_generation,now()+interval '15 minutes'
         FROM accounts WHERE id=$4 RETURNING session_id",
    ).bind(session_hash.as_slice()).bind(csrf).bind(grant).bind(admin).fetch_one(pool).await?;
    let mut context = rbac::CheckContext::new(admin);
    context.mfa_verified = true;
    context.session_proof = Some(rbac::SessionProof {
        session_hash,
        grant_hash,
    });
    Ok((context, session_id))
}

async fn dispatch(
    pool: &PgPool,
    admin: Uuid,
) -> Result<(Uuid, i64, String), Box<dyn std::error::Error>> {
    let world = Uuid::now_v7();
    let request_id = Uuid::now_v7();
    let operation_id = Uuid::now_v7();
    let target = json!({"world_id":world,"character_id":null,"account_ref":null,"node_id":null});
    let params = json!({});
    let reason = json!({"code":"MAINTENANCE","text":"Scheduled snapshot","ticket_ref":null});
    let unsigned = canonical::encode_wire(&json!({
        "contract":"oteryn.admin-control.v1","request_id":request_id,"admin_operation_id":operation_id,
        "operation":"world.save_now","operation_version":1,"kind":"command","target":target,
        "params":params,"dry_run":false,"actor":{"admin_id":admin,"roles":["game_operator"],
        "permission":"game.world.ops","mfa_at":"2026-12-07T12:00:00Z","step_up_at":null,
        "ip_hash":"fixture","session_ref":"fixture"},"reason":reason,"approvals":[],
        "risk_class":"R2","issued_at":"2026-12-07T12:00:00Z","expires_at":"2026-12-07T12:04:00Z",
        "nonce":"f3pCRDZf70mkYPmNCMz8Ag","signer_key_id":"recovery-test"
    }))?;
    let signature = SigningKey::from_bytes(&[11; 32]).sign(&unsigned).to_bytes();
    let signed = dispatch::exact_bytes(&dispatch::signed_request(&unsigned, &signature)?)?;
    let fingerprint = dispatch::fingerprint(&signed);
    sqlx::query("INSERT INTO admin_control_agents
                 (agent_id,build,catalog_digest,advertised_operations,served_worlds,served_nodes,owner_epoch)
                 VALUES('alpha','test',sha256(''::bytea),'[]',ARRAY[$1],ARRAY[]::text[],1)")
        .bind(world.to_string()).execute(pool).await?;
    sqlx::query("INSERT INTO admin_control_requests(request_id,admin_operation_id,operation,operation_version,
                 kind,target,params,params_digest,dry_run,risk_class,actor,reason,approvals,issued_at,
                 expires_at,nonce,signer_key_id,canonical_envelope,signature,status,agent_id,delivered_at)
                 VALUES($1,$2,'world.save_now',1,'command',$3,$4,sha256(convert_to($4::text,'UTF8')),
                 false,'R2',$5,$6,'[]','2026-12-07T12:00:00Z','2026-12-07T12:04:00Z',
                 decode('7f7a4244365fef49a460f98d08ccfc02','hex'),'recovery-test',$7,$8,
                 'expired','alpha','2026-12-07T12:00:01Z')")
        .bind(request_id).bind(operation_id).bind(target).bind(params).bind(admin)
        .bind(reason).bind(unsigned).bind(signature.as_slice()).execute(pool).await?;
    sqlx::query(
        "INSERT INTO admin_control_command_intents
         (id,requester,operation,target,params,reason,requester_evidence,dispatched)
         SELECT request_id,actor,operation,target,params,reason,
                convert_from(canonical_envelope,'UTF8')::jsonb->'actor',request_id
         FROM admin_control_requests
         WHERE request_id=$1",
    )
    .bind(request_id)
    .execute(pool)
    .await?;
    let event = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO audit_log(request_id,action,target,before,after)
         VALUES($1,'admin.control.delivered',$1::text,'null','{\"agent_id\":\"alpha\",\"owner_epoch\":1}') RETURNING id",
    ).bind(request_id).fetch_one(pool).await?;
    sqlx::query("INSERT INTO admin_control_admission VALUES('test',1,true,false)")
        .execute(pool)
        .await?;
    let route = format!("world/{world}");
    sqlx::query("INSERT INTO admin_control_route_owners VALUES('test',$1,'alpha',1)")
        .bind(&route)
        .execute(pool)
        .await?;
    let reference = sqlx::query_scalar(
        "INSERT INTO admin_control_deliveries(environment,delivery_id,logical_request_id,admin_operation_id,
         signed_request,request_fingerprint,mode,route,agent_id,owner_epoch,delivered_event_id)
         VALUES('test',$1,$1,$2,$3,$4,'execute',$5,'alpha',1,$6) RETURNING dispatch_ref",
    ).bind(request_id).bind(operation_id).bind(signed).bind(&fingerprint).bind(route).bind(event)
        .fetch_one(pool).await?;
    Ok((request_id, reference, fingerprint))
}

pub(crate) async fn fresh_replay_reader<'a>(
    pool: &PgPool,
    mfa: &'a Mfa,
    request_id: Uuid,
) -> Result<(rbac::CheckContext, crate::control::replay::StaffReplay<'a>), Box<dyn std::error::Error>>
{
    let cookie = Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = Uuid::now_v7().simple().to_string().repeat(2);
    let (context, _) = account(pool, mfa, &cookie, &csrf).await?;
    sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(context.account)
        .execute(pool)
        .await?;
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(SECRET.to_vec())
        .build()?
        .generate_current()
        .to_string();
    Ok((
        context,
        crate::control::replay::StaffReplay {
            request_id,
            password: Some(PASSWORD.into()),
            totp: Some(totp),
            mfa: Some(mfa),
        },
    ))
}

pub(crate) async fn post_fresh_replay(
    state: commands::Commands,
    keys: Arc<crate::control::recovery::Keys>,
    request_id: Uuid,
    history_ref: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let pool = state.pool.clone();
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let cookie = Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = Uuid::now_v7().simple().to_string().repeat(2);
    let (context, _) = account(&pool, &mfa, &cookie, &csrf).await?;
    sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(context.account)
        .execute(&pool)
        .await?;
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(SECRET.to_vec())
        .build()?
        .generate_current()
        .to_string();
    let mut request = request(
        request_id,
        &cookie,
        format!("_csrf={csrf}&history_ref={history_ref}&password={PASSWORD}&totp={totp}"),
    )?;
    *request.uri_mut() = format!("/console/commands/{request_id}/authorize-replay").parse()?;
    let app = replay_routes(state, Some(mfa), Some(keys))
        .layer(Extension(context))
        .layer(Extension(ConnectInfo(
            "192.0.2.19:1180".parse::<SocketAddr>()?,
        )))
        .route_layer(middleware::from_fn_with_state(
            session::SessionLayer::new(pool),
            session::middleware,
        ));
    Ok(app.oneshot(request).await?.status())
}

pub(crate) async fn authorize_recovery_for_test(
    pool: &PgPool,
    request_id: Uuid,
    reference: i64,
    operation: &str,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let cookie = Uuid::now_v7().simple().to_string().repeat(2);
    let csrf = Uuid::now_v7().simple().to_string().repeat(2);
    let (context, session_id) = account(pool, &mfa, &cookie, &csrf).await?;
    sqlx::query("UPDATE admin_control_command_intents SET approved_by=$2 WHERE dispatched=$1")
        .bind(request_id)
        .bind(context.account)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id, role_id) SELECT $1,id FROM roles WHERE key='game_operator'")
        .bind(context.account)
        .execute(pool)
        .await?;
    let allowlist = store::Phase2Allowlist::new(vec![operation.into()])?;
    let store = store::Store::new(pool.clone(), store::Config { enabled: true })
        .with_phase2_allowlist(allowlist);
    let app = action_routes(
        commands::Commands::new(pool.clone(), store, None, true),
        true,
        Some(mfa),
    )
    .layer(Extension(context))
    .layer(Extension(ConnectInfo(
        "192.0.2.18:1180".parse::<SocketAddr>()?,
    )))
    .route_layer(middleware::from_fn_with_state(
        session::SessionLayer::new(pool.clone()),
        session::middleware,
    ));
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(SECRET.to_vec())
        .build()?
        .generate_current()
        .to_string();
    let response = app
        .oneshot(request(
            request_id,
            &cookie,
            format!("_csrf={csrf}&dispatch_ref={reference}&password={PASSWORD}&totp={totp}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Ok(session_id)
}

#[tokio::test]
async fn gpo0_recovery_browser_and_grant_lifecycle() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database().await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let cookie = "ab".repeat(32);
    let csrf = "cd".repeat(32);
    let (context, session_id) = account(&pool, &mfa, &cookie, &csrf).await?;
    let (id, reference, fingerprint) = dispatch(&pool, context.account).await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_viewer'",
    )
    .bind(context.account)
    .execute(&pool)
    .await?;
    let app = action_routes(commands(pool.clone())?, true, Some(mfa))
        .layer(Extension(context))
        .layer(Extension(ConnectInfo(
            "192.0.2.18:1180".parse::<SocketAddr>()?,
        )))
        .route_layer(middleware::from_fn_with_state(
            session::SessionLayer::new(pool.clone()),
            session::middleware,
        ));
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(SECRET.to_vec())
        .build()?
        .generate_current()
        .to_string();
    let form = |token: &str, dispatch_ref: i64, password: &str, totp: &str| {
        format!("_csrf={token}&dispatch_ref={dispatch_ref}&password={password}{totp}")
    };
    let valid = format!("&totp={totp}");
    let response = |token: &str, reference: i64, password: &str, totp: &str| {
        let request = request(id, &cookie, form(token, reference, password, totp));
        let app = app.clone();
        async move { Ok::<_, Box<dyn std::error::Error>>(app.oneshot(request?).await?.status()) }
    };
    assert_eq!(
        response("bad", reference, PASSWORD, &valid).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        response(&csrf, reference, PASSWORD, &valid).await?,
        StatusCode::FORBIDDEN
    );
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='game_operator'",
    )
    .bind(context.account)
    .execute(&pool)
    .await?;
    assert_eq!(
        response(&csrf, reference, PASSWORD, "").await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        response(&csrf, reference, PASSWORD, "&totp=bad").await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        response(&csrf, 0, PASSWORD, &valid).await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        response(&csrf, reference + 1, PASSWORD, &valid).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        response(&csrf, reference, "wrong", &valid).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        response(&csrf, reference, PASSWORD, &valid).await?,
        StatusCode::NO_CONTENT
    );
    let evidence = EvidenceTarget {
        environment: "test",
        dispatch_ref: reference,
        request_fingerprint: &fingerprint,
    };
    let authorization = lookup_candidate(&pool, &evidence).await?;
    let invalid = EvidenceTarget {
        dispatch_ref: 0,
        ..evidence
    };
    assert!(matches!(
        lookup_candidate(&pool, &invalid).await,
        Err(Refusal::Invalid)
    ));
    let different = dispatch::fingerprint(b"another signed envelope");
    let mismatched = EvidenceTarget {
        request_fingerprint: &different,
        ..evidence
    };
    assert!(matches!(
        lookup_candidate(&pool, &mismatched).await,
        Err(Refusal::Forbidden)
    ));
    let expires_with_session: bool = sqlx::query_scalar(
        "SELECT a.expires_at=s.absolute_expires_at
         FROM admin_control_recovery_authorizations a JOIN web_sessions s USING(session_id)
         WHERE a.id=$1",
    )
    .bind(authorization)
    .fetch_one(&pool)
    .await?;
    assert!(expires_with_session);
    let duplicate = Uuid::now_v7();
    sqlx::query("INSERT INTO admin_control_recovery_authorizations
        SELECT $2,admin_id,request_id,dispatch_digest,capability,created_at,expires_at,consumed_at,session_id
        FROM admin_control_recovery_authorizations WHERE id=$1")
        .bind(authorization).bind(duplicate).execute(&pool).await?;
    assert!(matches!(
        lookup_candidate(&pool, &evidence).await,
        Err(Refusal::Forbidden)
    ));
    let mut tx = pool.begin().await?;
    assert!(matches!(
        consume_candidate(&mut tx, &pool, &evidence, authorization).await,
        Err(Refusal::Forbidden)
    ));
    tx.rollback().await?;
    sqlx::query("DELETE FROM admin_control_recovery_authorizations WHERE id=$1")
        .bind(duplicate)
        .execute(&pool)
        .await?;
    let (audits, confirmations): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM audit_log WHERE request_id=$1 AND actor=$2
            AND action='console.command.recovery_authorized' AND after->>'authorization_id'=$3::text
            AND (after->>'dispatch_ref')::bigint=$4),
           (SELECT count(*) FROM credential_security_events WHERE account_id=$2 AND kind='sudo_confirmed')",
    ).bind(id).bind(context.account).bind(authorization.to_string()).bind(reference).fetch_one(&pool).await?;
    assert_eq!((audits, confirmations), (1, 1));
    assert_consume_lock_order(&pool, &evidence, id, context.account, authorization).await?;
    let mut tx = pool.begin().await?;
    let expires = consume_candidate(&mut tx, &pool, &evidence, authorization).await?;
    tx.rollback().await?;
    let mut tx = pool.begin().await?;
    assert_eq!(
        consume_candidate(&mut tx, &pool, &evidence, authorization).await?,
        expires
    );
    tx.commit().await?;
    let mut tx = pool.begin().await?;
    assert!(matches!(
        consume_candidate(&mut tx, &pool, &evidence, authorization).await,
        Err(Refusal::Forbidden)
    ));
    assert_eq!(
        check_candidate(&mut tx, &pool, &evidence, authorization).await?,
        expires
    );
    tx.rollback().await?;
    let mut tx = pool.begin().await?;
    assert!(matches!(
        consume_candidate(&mut tx, &pool, &evidence, Uuid::nil()).await,
        Err(Refusal::Invalid)
    ));
    tx.rollback().await?;
    sqlx::query(
        "UPDATE admin_control_recovery_authorizations SET created_at=now()-interval '10 minutes',
        consumed_at=now()-interval '9 minutes',expires_at=now()-interval '8 minutes' WHERE id=$1",
    )
    .bind(authorization)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    assert!(matches!(
        check_candidate(&mut tx, &pool, &evidence, authorization).await,
        Err(Refusal::Forbidden)
    ));
    tx.rollback().await?;
    assert_eq!(
        crate::control::retention::purge_authorizations(&pool).await?,
        0
    );
    sqlx::query("UPDATE admin_control_recovery_authorizations SET created_at=now()-interval '25 hours',
        consumed_at=now()-interval '25 hours',expires_at=now()-interval '25 hours'+interval '1 minute' WHERE id=$1")
        .bind(authorization).execute(&pool).await?;
    assert_eq!(
        crate::control::retention::purge_authorizations(&pool).await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE request_id=$1
        AND action='console.command.recovery_authorized'"
        )
        .bind(id)
        .fetch_one(&pool)
        .await?,
        1
    );
    sqlx::query(
        "INSERT INTO admin_control_recovery_authorizations
        SELECT $1,$2,$3,$4,'game.world.ops',now(),now()+interval '1 minute',NULL,$5",
    )
    .bind(authorization)
    .bind(context.account)
    .bind(id)
    .bind(lock_digest(&pool, &evidence).await?)
    .bind(session_id)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    store::ownership_lock(&mut tx, false).await?;
    dispatch::ingress_lock(&mut tx, false).await?;
    rbac::lock_accounts_and_mutation(&mut tx, &[context.account]).await?;
    rbac::Change::revoke_affected_browser_credentials(
        &mut tx,
        rbac::CheckContext::new(context.account),
        Some(context.account),
        None,
    )
    .await?;
    tx.commit().await?;
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1)"
        )
        .bind(session_id)
        .fetch_one(&pool)
        .await?
    );
    let mut tx = pool.begin().await?;
    assert!(matches!(
        consume_candidate(&mut tx, &pool, &evidence, authorization).await,
        Err(Refusal::Forbidden)
    ));
    tx.rollback().await?;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

async fn lock_digest(pool: &PgPool, evidence: &EvidenceTarget<'_>) -> Result<String, Refusal> {
    let delivery = dispatch::delivery(pool, evidence.environment, evidence.dispatch_ref)
        .await?
        .ok_or(Refusal::Forbidden)?;
    Ok(Target::from_delivery(delivery)?.digest)
}

async fn assert_consume_lock_order(
    pool: &PgPool,
    evidence: &EvidenceTarget<'_>,
    request: Uuid,
    operator: Uuid,
    authorization: Uuid,
) -> TestResult {
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(operator)
        .execute(&mut *blocker)
        .await?;
    let consume = async {
        let mut tx = pool.begin().await?;
        consume_candidate(&mut tx, pool, evidence, authorization).await?;
        tx.rollback().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let check = async {
        let reached_account = async {
            loop {
                let mut probe = pool.begin().await?;
                let free: bool =
                    sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,17))")
                        .bind(request.to_string())
                        .fetch_one(&mut *probe)
                        .await?;
                probe.rollback().await?;
                if !free {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(1), reached_account).await??;
        // The request is fenced and the consumer is blocked on the operator.
        // Its authorization row must remain free until the operator lock is acquired.
        let mut probe = pool.begin().await?;
        sqlx::query(
            "SELECT id FROM admin_control_recovery_authorizations WHERE id=$1 FOR UPDATE NOWAIT",
        )
        .bind(authorization)
        .execute(&mut *probe)
        .await?;
        probe.rollback().await?;
        blocker.rollback().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    tokio::try_join!(consume, check)?;
    Ok(())
}

async fn operator(
    pool: &PgPool,
    mfa: &Mfa,
    cookie: &str,
    csrf: &str,
) -> Result<(rbac::CheckContext, Uuid, Router), Box<dyn std::error::Error>> {
    let (context, session_id) = account(pool, mfa, cookie, csrf).await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='game_operator'",
    )
    .bind(context.account)
    .execute(pool)
    .await?;
    let app = action_routes(commands(pool.clone())?, true, Some(mfa.clone()))
        .layer(Extension(context))
        .layer(Extension(ConnectInfo(
            "192.0.2.18:1180".parse::<SocketAddr>()?,
        )))
        .route_layer(middleware::from_fn_with_state(
            session::SessionLayer::new(pool.clone()),
            session::middleware,
        ));
    Ok((context, session_id, app))
}

async fn post_recovery(
    app: Router,
    id: Uuid,
    reference: i64,
    cookie: &str,
    csrf: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let totp = totp_rs::Builder::new()
        .with_algorithm(totp_rs::Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(SECRET.to_vec())
        .build()?
        .generate_current()
        .to_string();
    let form = format!("_csrf={csrf}&dispatch_ref={reference}&password={PASSWORD}&totp={totp}");
    Ok(app.oneshot(request(id, cookie, form)?).await?.status())
}

#[tokio::test]
async fn gpo0_recovery_refuses_unrelated_operator_at_every_authority_check() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database().await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let cookie = "ab".repeat(32);
    let csrf = "cd".repeat(32);
    let (operator, session_id, app) = operator(&pool, &mfa, &cookie, &csrf).await?;
    let (id, reference, fingerprint) = dispatch(&pool, Uuid::now_v7()).await?;
    let evidence = EvidenceTarget {
        environment: "test",
        dispatch_ref: reference,
        request_fingerprint: &fingerprint,
    };
    let posted = post_recovery(app, id, reference, &cookie, &csrf).await?;
    let authorization = Uuid::now_v7();
    // Model a row issued under the old operation-only policy.
    sqlx::query("DELETE FROM admin_control_recovery_authorizations WHERE request_id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO admin_control_recovery_authorizations
         VALUES($1,$2,$3,$4,'game.world.ops',now(),now()+interval '1 minute',NULL,$5)",
    )
    .bind(authorization)
    .bind(operator.account)
    .bind(id)
    .bind(lock_digest(&pool, &evidence).await?)
    .bind(session_id)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let consumed = consume_candidate(&mut tx, &pool, &evidence, authorization).await;
    tx.rollback().await?;
    sqlx::query(
        "UPDATE admin_control_recovery_authorizations SET consumed_at=clock_timestamp() WHERE id=$1",
    )
    .bind(authorization)
    .execute(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    let revalidated = check_candidate(&mut tx, &pool, &evidence, authorization).await;
    tx.rollback().await?;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    assert_eq!(
        (
            posted,
            matches!(consumed, Err(Refusal::Forbidden)),
            matches!(revalidated, Err(Refusal::Forbidden)),
        ),
        (StatusCode::FORBIDDEN, true, true)
    );
    Ok(())
}

#[tokio::test]
async fn gpo0_recovery_replaces_authorization_after_staff_kick() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database().await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let csrf = "cd".repeat(32);
    let cookie = "ab".repeat(32);
    let (original, session_id, app) = operator(&pool, &mfa, &cookie, &csrf).await?;
    let (id, reference, fingerprint) = dispatch(&pool, original.account).await?;
    let evidence = EvidenceTarget {
        environment: "test",
        dispatch_ref: reference,
        request_fingerprint: &fingerprint,
    };
    assert_eq!(
        post_recovery(app, id, reference, &cookie, &csrf).await?,
        StatusCode::NO_CONTENT
    );
    let stale = lookup_candidate(&pool, &evidence).await?;
    let cookie = "ef".repeat(32);
    let (replacement, _, app) = operator(&pool, &mfa, &cookie, &csrf).await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key='moderator'",
    )
    .bind(replacement.account)
    .execute(&pool)
    .await?;
    let players = crate::players::Players::new(
        pool.clone(),
        crate::players::Flags {
            players: true,
            game_revocation_export: true,
            ..Default::default()
        },
        web::PortalIdentity::configured(pool.clone()),
        crate::players::IdentityAccounts {
            accounts: oteryn_identity::accounts::Accounts { pool: pool.clone() },
            projection: None,
        },
    );
    players
        .kick(
            replacement,
            original.account,
            Uuid::now_v7(),
            "Revoke recovery session",
        )
        .await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE session_id=$1)"
        )
        .bind(session_id)
        .fetch_one(&pool)
        .await?
    );
    let lookup_after_kick = lookup_candidate(&pool, &evidence).await;
    sqlx::query("UPDATE admin_control_command_intents SET approved_by=$2 WHERE id=$1")
        .bind(id)
        .bind(replacement.account)
        .execute(&pool)
        .await?;
    let posted = post_recovery(app, id, reference, &cookie, &csrf).await?;
    assert_eq!(
        (matches!(lookup_after_kick, Err(Refusal::Forbidden)), posted),
        (true, StatusCode::NO_CONTENT)
    );
    let current = lookup_candidate(&pool, &evidence).await?;
    assert_ne!(current, stale);
    let mut tx = pool.begin().await?;
    assert!(matches!(
        consume_candidate(&mut tx, &pool, &evidence, stale).await,
        Err(Refusal::Forbidden)
    ));
    tx.rollback().await?;
    let mut tx = pool.begin().await?;
    consume_candidate(&mut tx, &pool, &evidence, current).await?;
    tx.commit().await?;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn gpo0_recovery_console_start_purges_expired_authorization_with_flag_off() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (pool, root, schema) = database().await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let cookie = "ab".repeat(32);
    let csrf = "cd".repeat(32);
    let (operator, _, app) = operator(&pool, &mfa, &cookie, &csrf).await?;
    let (id, reference, _) = dispatch(&pool, operator.account).await?;
    assert_eq!(
        post_recovery(app, id, reference, &cookie, &csrf).await?,
        StatusCode::NO_CONTENT
    );
    sqlx::query(
        "UPDATE admin_control_recovery_authorizations SET created_at=now()-interval '24 hours',
         expires_at=now()-interval '23 hours 55 minutes' WHERE request_id=$1",
    )
    .bind(id)
    .execute(&pool)
    .await?;

    // Start the actual console recovery routes with the default-off process setting.
    let app = routes(commands(pool.clone())?);
    let response = app.oneshot(request(id, &cookie, String::new())?).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let swept = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let still_present: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM admin_control_recovery_authorizations WHERE request_id=$1)",
            )
            .bind(id)
            .fetch_one(&pool)
            .await?;
            if !still_present {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    swept??;
    Ok(())
}
