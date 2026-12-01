#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! Gateway login contract §19.1-§19.3 through the composed issuer: protocol 3
//! channel listing and selection, the channel refusal, Decision M1, the play
//! generation fence and recovery handle issuance, with protocol 2 unchanged.
use super::*;
use oteryn_internal_api::canonical::Value;
use sqlx::Row;

const OBSCURA: &str = "01934f10-7c03-7001-805b-3b1122334402";
const PYTHERA: &str = "01934f10-7c03-7001-805b-3b1122334403";
const MIRROR: &str = "01934f10-7c03-7001-805b-3b1122334404";

fn login3(ticket: &str, attempt: Uuid, channel: Option<&str>) -> String {
    let channel = channel.map_or("null".to_owned(), |c| format!("\"{c}\""));
    format!(
        r#"{{"protocol_version":3,"game_login_ticket":"{ticket}","attempt_ref":"{attempt}","character_id":"{CHARACTER}","channel_id":{channel},"offer":{{"client_build":"0.1.0+test","client_platform":"windows","transports":[{{"protocol_major":1,"transport_profile":1,"alpn":"oteryn-game/1"}}]}}}}"#
    )
}
fn entry(channel: &str, key: &str, label: &str) -> String {
    format!(r#"{{"channel_id":"{channel}","key":"{key}","label":"{label}"}}"#)
}
fn refusal3(code: &str, class: &str, attempt: Uuid, channels: &[String]) -> String {
    let mut body = format!(
        r#"{{"protocol_version":3,"error":{{"code":"{code}","public_class":"{class}"}},"attempt_ref":"{attempt}""#
    );
    if !channels.is_empty() {
        body.push_str(&format!(r#","channels":[{}]"#, channels.join(",")));
    }
    body.push('}');
    body
}
fn success3(
    body: &[u8],
    raw: &str,
) -> Result<oteryn_gateway::v3::Success, Box<dyn std::error::Error>> {
    let request: oteryn_gateway::wire::Request = serde_json::from_str(raw)?;
    Ok(oteryn_gateway::v3::parse_success(body, &request)
        .ok_or_else(|| format!("not a §19.2.4 success: {}", String::from_utf8_lossy(body)))?)
}
fn keys(success: &oteryn_gateway::v3::Success) -> Vec<&str> {
    success.channels.iter().map(|c| c.key.as_str()).collect()
}

impl Database {
    /// The three U19 channels of one World, each with its own route record,
    /// scope assignment and fresh runtime report (§19.2.1, §19.2.2).
    async fn three_channels(&self, grants: &mut Grants) -> TestResult {
        self.execute("UPDATE game_channels SET channel_key='antica'")
            .await?;
        for (source, channel, key) in [(2, OBSCURA, "obscura"), (3, PYTHERA, "pythera")] {
            let host = format!("{key}.example.test");
            let revision =
                admission::route_revision(1, WORLD.parse()?, channel.parse()?, &host, 7172, &host)?;
            sqlx::query("INSERT INTO game_channels (world_id,channel_id,channel_key,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision,native_login_enabled) VALUES ($1,$2,$3,$4,7172,$4,1,$5,true)")
                .bind(WORLD.parse::<Uuid>()?).bind(channel.parse::<Uuid>()?).bind(key).bind(&host).bind(&revision)
                .execute(&self.pool).await?;
            sqlx::query("INSERT INTO native_scope_assignments (world_id,channel_id,assignment_epoch,ownership_generation,node_identity,assigned_at) VALUES ($1,$2,1,1,'node',0)")
                .bind(WORLD.parse::<Uuid>()?).bind(channel.parse::<Uuid>()?)
                .execute(&self.pool).await?;
            self.report_with(
                &revision,
                source,
                &[("channel_id", Value::String(channel.into()))],
            )
            .await?;
        }
        grants.issuance.runtime.peers[0].scopes = vec![
            (WORLD.parse()?, CHANNEL.parse()?),
            (WORLD.parse()?, OBSCURA.parse()?),
            (WORLD.parse()?, PYTHERA.parse()?),
        ];
        Ok(())
    }
    fn protocol3_app(
        &self,
        grants: &Grants,
        handles: admission::Handles,
    ) -> Result<Router, Box<dyn std::error::Error>> {
        self.admission_v3(
            grants.issuance.clone(),
            grants.issuance.signer.clone(),
            Some(admission::Protocol3 {
                runtime: grants.issuance.runtime.clone(),
                handles,
            }),
        )
    }
    async fn handle_row(
        &self,
        handle: &str,
    ) -> Result<(Option<i64>, i64, Option<Uuid>, i64), Box<dyn std::error::Error>> {
        let hash = admission::handle_hash(handle).ok_or("handle shape")?;
        let row = sqlx::query("SELECT revoked_at, play_generation, device_family_id, expires_at - issued_at AS lifetime FROM native_recovery_handles WHERE handle_hash=$1")
            .bind(&hash[..]).fetch_one(&self.pool).await?;
        Ok((
            row.try_get("revoked_at")?,
            row.try_get("play_generation")?,
            row.try_get("device_family_id")?,
            row.try_get("lifetime")?,
        ))
    }
}

#[tokio::test]
async fn pg_protocol3_lists_selects_and_refuses_channels() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let mut grants = db.grants().await?;
    db.three_channels(&mut grants).await?;
    let account = db.account().await?;
    db.publish(account).await?;
    let app = db.protocol3_app(&grants, admission::Handles::Off)?;

    // Automatic: the lowest canonical candidate, every candidate listed.
    let native = db.native_ticket(account).await?;
    let attempt = Uuid::now_v7();
    let raw = login3(&native, attempt, None);
    let (status, body) = admit(app.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let success = success3(&body, &raw)?;
    assert_eq!(
        (
            success.channel_id.as_str(),
            success.channel_selection.as_str()
        ),
        (CHANNEL, "automatic")
    );
    assert_eq!(keys(&success), ["antica", "obscura", "pythera"]);
    assert_eq!(success.endpoint.host, ROUTE_HOST);
    assert!(success.recovery.is_none());
    assert!(String::from_utf8(body)?.ends_with(r#","recovery":null}"#));
    // §8: the grant is the protocol 2 grant, with the selected channel.
    let (input, _) = success.grant.token.rsplit_once('.').expect("token");
    let payload = URL_SAFE_NO_PAD.decode(input.split_once('.').expect("token").1)?;
    let claims: serde_json::Value = serde_json::from_slice(&payload)?;
    assert_eq!(claims["channel_id"], CHANNEL);
    assert_eq!(claims["route_revision"], grants.revision.as_str());
    // A retry replays the same grant; a protocol 2 body under the same
    // attempt_ref is a conflict (the version is bound into the digest).
    let (status, again) = admit(app.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(success3(&again, &raw)?.grant.token, success.grant.token);
    let (status, body) = admit(
        app.clone(),
        SERVICE,
        login_body(&native, attempt, CHARACTER),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        refusal("NATIVE_LOGIN_ATTEMPT_CONFLICT", "RETRY_LOGIN", attempt)
    );

    // Requested.
    let native = db.native_ticket(account).await?;
    let raw = login3(&native, Uuid::now_v7(), Some(OBSCURA));
    let (status, body) = admit(app.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let success = success3(&body, &raw)?;
    assert_eq!(
        (
            success.channel_id.as_str(),
            success.channel_selection.as_str(),
            success.endpoint.host.as_str()
        ),
        (OBSCURA, "requested", "obscura.example.test")
    );

    // §19.2.5: a requested non-candidate while others are candidates. The
    // transaction rolls back, so the same ticket works with a listed channel.
    db.execute("UPDATE game_channels SET native_login_enabled=false WHERE channel_key='pythera'")
        .await?;
    let native = db.native_ticket(account).await?;
    let attempt = Uuid::now_v7();
    let (status, body) = admit(
        app.clone(),
        SERVICE,
        login3(&native, attempt, Some(PYTHERA)),
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        String::from_utf8(body)?,
        refusal3(
            "NATIVE_LOGIN_CHANNEL_UNAVAILABLE",
            "TEMPORARILY_UNAVAILABLE",
            attempt,
            &[
                entry(CHANNEL, "antica", "Antica"),
                entry(OBSCURA, "obscura", "Obscura")
            ]
        )
    );
    assert!(!db.ticket_used(&native).await?);
    let raw = login3(&native, Uuid::now_v7(), Some(OBSCURA));
    let (status, _) = admit(app.clone(), SERVICE, raw).await?;
    assert_eq!(status, StatusCode::OK);

    // Decision M1: a second valid record on antica's (host, port) routes
    // nowhere for both; protocol 2 selection is unchanged by it.
    let mirror = admission::route_revision(
        1,
        WORLD.parse()?,
        MIRROR.parse()?,
        ROUTE_HOST,
        7172,
        ROUTE_HOST,
    )?;
    sqlx::query("INSERT INTO game_channels (world_id,channel_id,channel_key,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision,native_login_enabled) VALUES ($1,$2,'mirror',$3,7172,$3,1,$4,true)")
        .bind(WORLD.parse::<Uuid>()?).bind(MIRROR.parse::<Uuid>()?).bind(ROUTE_HOST).bind(&mirror)
        .execute(&db.pool).await?;
    let native = db.native_ticket(account).await?;
    let raw = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(app.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let success = success3(&body, &raw)?;
    assert_eq!(success.channel_id, OBSCURA);
    assert_eq!(keys(&success), ["obscura"]);
    let native = db.native_ticket(account).await?;
    let raw = login_body(&native, Uuid::now_v7(), CHARACTER);
    let (status, body) = admit(app.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let request: oteryn_gateway::wire::Request = serde_json::from_str(&raw)?;
    let v2 = oteryn_gateway::wire::parse_success(&body, &request).expect("protocol 2 success");
    assert_eq!(v2.channel_id, CHANNEL);
    assert!(!String::from_utf8(body)?.contains("channels"));

    // A keyless channel is never a protocol 3 candidate.
    db.execute("UPDATE game_channels SET channel_key=NULL WHERE channel_key='obscura'")
        .await?;
    let native = db.native_ticket(account).await?;
    let attempt = Uuid::now_v7();
    let (status, body) = admit(
        app.clone(),
        SERVICE,
        login3(&native, attempt, Some(OBSCURA)),
    )
    .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        String::from_utf8(body)?,
        refusal3(
            "NATIVE_LOGIN_ROUTE_UNAVAILABLE",
            "TEMPORARILY_UNAVAILABLE",
            attempt,
            &[]
        )
    );

    // §19.1: with the switch off every protocol 3 request is unsupported.
    let attempt = Uuid::now_v7();
    let (status, body) = admit(
        db.admission_with(grants.issuance.clone())?,
        SERVICE,
        login3(&native, attempt, None),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        refusal(
            "NATIVE_LOGIN_UNSUPPORTED_VERSION",
            "CLIENT_UPDATE_REQUIRED",
            attempt
        )
    );
    assert!(!db.ticket_used(&native).await?);
    db.close().await
}

#[tokio::test]
async fn pg_protocol3_recovery_handles_bind_fence_and_revoke() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let mut grants = db.grants().await?;
    db.three_channels(&mut grants).await?;
    let account = db.account().await?;
    db.publish(account).await?;
    let unbound = db.protocol3_app(
        &grants,
        admission::Handles::On {
            lifetime_seconds: 43200,
            require_device_binding: false,
            devices_enabled: true,
        },
    )?;
    let generation = |db: &Database| {
        let pool = db.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT generation FROM native_play_generations WHERE account_id=$1",
            )
            .bind(account)
            .fetch_one(&pool)
            .await
        }
    };

    // Issued in the fresh transaction; only the hash is stored.
    let native = db.native_ticket(account).await?;
    let raw = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(unbound.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let first = success3(&body, &raw)?.recovery.expect("handle");
    assert!((43190..=43200).contains(&first.expires_in));
    assert_eq!(db.handle_row(&first.handle).await?, (None, 1, None, 43200));
    let stored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_admissions WHERE position(convert_to($1,'UTF8') IN response_body) > 0",
    )
    .bind(&first.handle)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, 0, "the plaintext handle is never stored");

    // A retry mints a new handle with the same bindings and revokes the old.
    let (status, again) = admit(unbound.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let second = success3(&again, &raw)?.recovery.expect("replacement");
    assert_ne!(second.handle, first.handle);
    assert!(db.handle_row(&first.handle).await?.0.is_some());
    assert_eq!(db.handle_row(&second.handle).await?, (None, 1, None, 43200));

    // Every committed fresh attempt advances the play generation and revokes
    // older handles, under protocol 3 and protocol 2 alike.
    let native = db.native_ticket(account).await?;
    let raw3 = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(unbound.clone(), SERVICE, raw3.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let third = success3(&body, &raw3)?.recovery.expect("handle");
    assert_eq!(generation(&db).await?, 2);
    assert!(db.handle_row(&second.handle).await?.0.is_some());
    assert_eq!(db.handle_row(&third.handle).await?.1, 2);
    let native = db.native_ticket(account).await?;
    let (status, _) = admit(
        unbound.clone(),
        SERVICE,
        login_body(&native, Uuid::now_v7(), CHARACTER),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(generation(&db).await?, 3);
    assert!(db.handle_row(&third.handle).await?.0.is_some());
    // A revoked handle is never revived by a retry.
    let (status, body) = admit(unbound.clone(), SERVICE, raw3.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(success3(&body, &raw3)?.recovery.is_none());

    // Binding required and no device family on the ticket: "recovery": null.
    let bound = db.protocol3_app(
        &grants,
        admission::Handles::On {
            lifetime_seconds: 3600,
            require_device_binding: true,
            devices_enabled: true,
        },
    )?;
    let native = db.native_ticket(account).await?;
    let raw = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(bound.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(success3(&body, &raw)?.recovery.is_none());

    // The original two-member remembered enrollment creates a live family with
    // no device key: it never satisfies required binding ("recovery": null).
    let unkeyed = Uuid::now_v7();
    let now = db.now().await?;
    sqlx::query("INSERT INTO device_sessions (id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at,persistence_class) SELECT $1,$2,$3,$4,game_auth_generation,native_security_generation,$5,$5,'remembered' FROM accounts WHERE id=$2")
        .bind(unkeyed).bind(account).bind(Uuid::now_v7()).bind(unkeyed.to_string())
        .bind(now + 600)
        .execute(&db.pool).await?;
    let native = db.native_ticket(account).await?;
    sqlx::query("UPDATE game_login_tickets SET device_family_id=$1 WHERE ticket_hash=$2")
        .bind(unkeyed)
        .bind(&Sha256::digest(native.as_bytes())[..])
        .execute(&db.pool)
        .await?;
    let raw = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(bound.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert!(success3(&body, &raw)?.recovery.is_none());
    let handles: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM native_recovery_handles WHERE device_family_id=$1",
    )
    .bind(unkeyed)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(handles, 0);

    // A live keyed device family binds the handle and caps its expiry at the
    // family's absolute deadline; revoking the family revokes the handle (DB-6).
    let family = Uuid::now_v7();
    let now = db.now().await?;
    sqlx::query("INSERT INTO device_sessions (id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at,persistence_class,device_public_key,device_key_thumbprint) SELECT $1,$2,$3,$4,game_auth_generation,native_security_generation,$5,$5,'session',$6,$7 FROM accounts WHERE id=$2")
        .bind(family).bind(account).bind(Uuid::now_v7()).bind(family.to_string())
        .bind(now + 600).bind(&[7u8; 32][..]).bind(URL_SAFE_NO_PAD.encode(Sha256::digest([7u8; 32])))
        .execute(&db.pool).await?;
    let native = db.native_ticket(account).await?;
    sqlx::query("UPDATE game_login_tickets SET device_family_id=$1 WHERE ticket_hash=$2")
        .bind(family)
        .bind(&Sha256::digest(native.as_bytes())[..])
        .execute(&db.pool)
        .await?;
    let raw = login3(&native, Uuid::now_v7(), None);
    let (status, body) = admit(bound.clone(), SERVICE, raw.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let handle = success3(&body, &raw)?.recovery.expect("bound handle");
    assert!(
        (590..=600).contains(&handle.expires_in),
        "{}",
        handle.expires_in
    );
    let (revoked, _, bound_family, _) = db.handle_row(&handle.handle).await?;
    assert_eq!((revoked, bound_family), (None, Some(family)));
    sqlx::query("UPDATE device_sessions SET revoked_at=$2 WHERE id=$1")
        .bind(family)
        .bind(now)
        .execute(&db.pool)
        .await?;
    assert!(db.handle_row(&handle.handle).await?.0.is_some());
    db.close().await
}

const RELEASE_V2: &str = "/release/health";
const RELEASE_V3: &str = "/release-protocol3/health";

fn release_app(
    pool: PgPool,
    issuance: admission::Issuance,
    protocol3: Option<admission::Protocol3>,
    recovery: Option<admission::RecoveryIssuer>,
) -> Result<Router, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let token = dir.path().join("current");
    std::fs::write(&token, format!("{:x}\n", Sha256::digest(SERVICE)))?;
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let projection = Database::projection_settings();
    let release = crate::readiness::issuer_routes(
        pool.clone(),
        &issuance,
        &projection,
        protocol3.as_ref(),
        recovery.as_ref(),
        |key| match key {
            "PORTAL_NATIVE_ADMISSIONS_ENABLED" => Some("true".into()),
            "PORTAL_GATEWAY_TOKEN_SHA256_FILE" => Some(token.to_string_lossy().into_owned()),
            _ => None,
        },
    );
    Ok(admission::router_with_release(
        pool,
        admission::AdmissionConfig {
            enabled: true,
            tokens: Some(admission::ServiceTokens::from_files(&token, None)?),
            signer: issuance.signer.clone(),
            protocol3,
            recovery,
            ..Default::default()
        },
        Arc::new(admission_accounts()),
        Arc::new(admission_authority(&projection, issuance)),
        release,
    ))
}

async fn assert_release(app: &Router, path: &str, expected: StatusCode) -> TestResult {
    let (status, body) = send(app.clone(), bearer("GET", path, SERVICE, "")).await?;
    assert_eq!(status, expected, "{path}");
    assert!(body.is_empty());
    Ok(())
}

fn without_handles(grants: &Grants) -> admission::Protocol3 {
    admission::Protocol3 {
        runtime: grants.issuance.runtime.clone(),
        handles: admission::Handles::Off,
    }
}

#[tokio::test]
async fn pg_release_issuer_rejects_expired_game_evidence_for_both_protocols() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let result = check_expired_game_evidence(&db).await;
    db.close().await?;
    result
}

async fn check_expired_game_evidence(db: &Database) -> TestResult {
    let grants = db.grants().await?;
    db.execute("UPDATE game_channels SET channel_key='antica'")
        .await?;
    let account = db.account().await?;
    db.publish(account).await?;
    let schema = db.schema.clone();
    let probe_pool = PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |connection, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false), set_config('default_transaction_isolation', 'repeatable read', false)")
                    .bind(schema).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let app = release_app(
        probe_pool.clone(),
        grants.issuance.clone(),
        Some(without_handles(&grants)),
        None,
    )?;
    let native2 = db.native_ticket(account).await?;
    let native3 = db.native_ticket(account).await?;
    let v2 = login_body(&native2, Uuid::now_v7(), CHARACTER);
    let v3 = login3(&native3, Uuid::now_v7(), None);
    let requests = [(RELEASE_V2, &v2), (RELEASE_V3, &v3)];

    let (unauthorized, _) = send(app.clone(), bearer("GET", RELEASE_V2, "wrong", "")).await?;
    assert_eq!(unauthorized, StatusCode::UNAUTHORIZED);
    for (path, _) in requests {
        assert_release(&app, path, StatusCode::OK).await?;
    }

    for sql in [
        "UPDATE account_character_feed SET complete_through = complete_through - 60",
        "UPDATE native_runtime_status_reports SET observed_at = observed_at - 60",
    ] {
        db.execute(sql).await?;
        for (path, request) in requests {
            let (status, body) = admit(app.clone(), SERVICE, request.clone()).await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(String::from_utf8(body)?.contains("NATIVE_LOGIN_ROUTE_UNAVAILABLE"));
            assert_release(&app, path, StatusCode::SERVICE_UNAVAILABLE).await?;
        }
        db.nothing_committed(&native2).await?;
        db.nothing_committed(&native3).await?;
        // Restore a usable watermark and publish a fresh runtime report.
        db.execute("UPDATE account_character_feed SET complete_through = floor(extract(epoch FROM clock_timestamp()))::bigint - 1").await?;
        db.report(&grants.revision, 2).await?;
    }

    // The report can expire while selection waits for a route publisher.
    let mut publisher = db.pool.begin().await?;
    let publisher_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *publisher)
        .await?;
    sqlx::query("SELECT channel_id FROM game_channels FOR UPDATE")
        .execute(&mut *publisher)
        .await?;
    let request = bearer("GET", RELEASE_V3, SERVICE, "");
    let probe = tokio::spawn(app.clone().oneshot(request));
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(publisher_pid)
            .fetch_one(&db.pool)
            .await?;
            if blocked {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await??;
    db.execute("UPDATE native_runtime_status_reports SET observed_at=observed_at-60")
        .await?;
    publisher.rollback().await?;
    assert_eq!(probe.await??.status(), StatusCode::SERVICE_UNAVAILABLE);
    db.report(&grants.revision, 3).await?;

    // The protocol 3 selector also uses Registry keys, unlike protocol 2.
    db.execute("UPDATE game_channels SET channel_key=NULL")
        .await?;
    assert_release(&app, RELEASE_V2, StatusCode::OK).await?;
    assert_release(&app, RELEASE_V3, StatusCode::SERVICE_UNAVAILABLE).await?;
    let (status, _) = admit(app.clone(), SERVICE, v3.clone()).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    db.nothing_committed(&native3).await?;
    db.execute("UPDATE game_channels SET channel_key='antica'")
        .await?;

    for (path, request) in requests {
        assert_release(&app, path, StatusCode::OK).await?;
        let (status, body) = admit(app.clone(), SERVICE, request.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let (status, replay) = admit(app.clone(), SERVICE, request.clone()).await?;
        assert_eq!((status, replay), (StatusCode::OK, body));
    }
    assert!(db.ticket_used(&native2).await?);
    assert!(db.ticket_used(&native3).await?);
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM native_play_generations")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(generation, 2);
    probe_pool.close().await;
    Ok(())
}

#[tokio::test]
async fn pg_release_issuer_checks_shared_database_grants_with_recovery_off() -> TestResult {
    let db = Database::open().await?.ok_or("PostgreSQL required")?;
    let role = format!("release_issuer_{}", Uuid::now_v7().simple());
    let ddl = |statement: String| async {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&db.admin)
            .await
    };
    ddl(format!("CREATE ROLE {role} NOLOGIN")).await?;
    ddl(format!("GRANT USAGE ON SCHEMA {} TO {role}", db.schema)).await?;
    ddl(format!(
        "GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA {} TO {role}",
        db.schema
    ))
    .await?;
    let schema = db.schema.clone();
    let connection_role = role.clone();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |connection, _| {
            let role = connection_role.clone();
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
                    .execute(&mut *connection)
                    .await?;
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(schema)
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let result = check_shared_grants(&db, &pool, &role).await;
    pool.close().await;
    let admin = db.admin.clone();
    let schema = db.schema.clone();
    // Dropping the fixture schema also removes its role grants.
    db.pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
        .execute(&admin)
        .await?;
    admin.close().await;
    result
}

async fn check_shared_grants(db: &Database, pool: &PgPool, role: &str) -> TestResult {
    let mut grants = db.grants().await?;
    db.execute("UPDATE game_channels SET channel_key='antica'")
        .await?;
    let account = db.account().await?;
    db.publish(account).await?;
    // Reopen the custody under the restricted issuer pool. The fixture's
    // owner-role signer holds its exclusive file lock until dropped.
    drop(grants.issuance.signer.take());
    let mut running = issuance(pool.clone(), grants.lookup(&[]))?;
    running.runtime = grants.issuance.runtime.clone();
    assert!(
        running.signer.is_some(),
        "restricted issuer did not load signer"
    );
    let current_user: String = sqlx::query_scalar("SELECT current_user")
        .fetch_one(pool)
        .await?;
    assert_eq!(current_user, role);
    let app2 = release_app(pool.clone(), running.clone(), None, None)?;
    let app3 = release_app(pool.clone(), running, Some(without_handles(&grants)), None)?;
    assert_release(&app2, RELEASE_V3, StatusCode::NOT_FOUND).await?;

    let native2 = db.native_ticket(account).await?;
    let native3 = db.native_ticket(account).await?;
    let v2 = login_body(&native2, Uuid::now_v7(), CHARACTER);
    let v3 = login3(&native3, Uuid::now_v7(), None);
    let requests = [(&app2, RELEASE_V2, &v2), (&app3, RELEASE_V3, &v3)];
    for (app, path, _) in requests {
        assert_release(app, path, StatusCode::OK).await?;
    }
    let charged: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM native_admission_budgets)")
            .fetch_one(&db.pool)
            .await?;
    assert!(!charged, "readiness consumes no admission budget");

    for (privilege, relation) in [
        ("SELECT", "native_recoveries"),
        ("INSERT", "native_play_generations"),
        ("UPDATE", "native_recovery_handles"),
        ("UPDATE", "native_admission_budgets"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "REVOKE {privilege} ON {relation} FROM {role}"
        )))
        .execute(&db.pool)
        .await?;
        for (app, path, request) in requests {
            let (status, body) = admit(app.clone(), SERVICE, request.clone()).await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(String::from_utf8(body)?.contains("NATIVE_LOGIN_UNAVAILABLE"));
            assert_release(app, path, StatusCode::SERVICE_UNAVAILABLE).await?;
        }
        db.nothing_committed(&native2).await?;
        db.nothing_committed(&native3).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT {privilege} ON {relation} TO {role}"
        )))
        .execute(&db.pool)
        .await?;
    }

    for (app, path, request) in requests {
        assert_release(app, path, StatusCode::OK).await?;
        let (status, body) = admit(app.clone(), SERVICE, request.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }
    assert!(db.ticket_used(&native2).await?);
    assert!(db.ticket_used(&native3).await?);
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM native_play_generations")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(generation, 2);
    Ok(())
}

#[path = "game_login_recovery_tests.rs"]
mod recovery;

#[tokio::test]
async fn pg_protocol3_uses_channel_key_from_route_publisher() -> TestResult {
    let Some(db) = Database::open().await? else {
        return Ok(());
    };
    let grants = db.grants().await?;
    let account = db.account().await?;
    db.publish(account).await?;
    let app = db.protocol3_app(&grants, admission::Handles::Off)?;
    let ticket = db.native_ticket(account).await?;
    let attempt = Uuid::now_v7();
    let login = login3(&ticket, attempt, None);
    let (status, body) = admit(app.clone(), SERVICE, login.clone()).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        String::from_utf8(body)?,
        refusal3(
            "NATIVE_LOGIN_ROUTE_UNAVAILABLE",
            "TEMPORARILY_UNAVAILABLE",
            attempt,
            &[],
        )
    );
    assert!(!db.ticket_used(&ticket).await?);

    let operator = db.account().await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO roles(id,key,built_in) VALUES ($1,'route_test_operator',false)")
        .bind(role)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'game.world.admin')")
        .bind(role)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(operator)
        .bind(role)
        .execute(&db.pool)
        .await?;
    let published = crate::game_route_cli::execute(
        &db.pool,
        operator,
        &serde_json::json!({
            "worldId": WORLD, "name": "Oteryn", "channelId": CHANNEL,
            "host": ROUTE_HOST, "port": 7172, "tlsServerName": ROUTE_HOST,
            "version": 1, "channelKey": "antica",
        }),
    )
    .await?;
    assert_eq!(published["routeRevision"], grants.revision.as_str());
    let (status, body) = admit(app, SERVICE, login).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        keys(&success3(&body, &login3(&ticket, attempt, None))?),
        ["antica"]
    );
    db.close().await
}
