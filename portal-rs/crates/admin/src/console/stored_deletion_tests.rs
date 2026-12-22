use super::*;
use crate::control::catalog::DELETION_STATUS;

const CASE: &str = "case-17";

struct Subject {
    world: String,
    character: Uuid,
    owner: Uuid,
    path: String,
}

async fn subject(pool: &PgPool, world: Uuid) -> Result<Subject, sqlx::Error> {
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('owner@example.invalid','test-only','active',clock_timestamp(),'en') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let character = Uuid::now_v7();
    sqlx::query("INSERT INTO account_character_snapshots
        (account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest)
        VALUES ($1,'game','1','1',0,decode(repeat('00',32),'hex'))")
        .bind(owner).execute(pool).await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES ($1,$2,$3,'Test Character','AVAILABLE')",
    )
    .bind(owner)
    .bind(character)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
        from_projection_revision,to_projection_revision,projection_epoch,recovery_generation)
        VALUES ($1,$2,$3,1,1,1,1,1)",
    )
    .bind(character)
    .bind(owner)
    .bind(world)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',
        complete_through=floor(extract(epoch FROM clock_timestamp()))::bigint,
        observed_at=floor(extract(epoch FROM clock_timestamp()))::bigint WHERE id=1")
        .execute(pool).await?;
    Ok(Subject {
        world: world.to_string(),
        character,
        owner,
        path: format!("/en/admin/console/characters/{world}/{character}"),
    })
}

fn guarded(channel: StoredChannel, actor: Uuid) -> Router {
    let pool = channel.pool.clone();
    web::guarded(
        super::super::super::configured_routes(pool.clone(), true, channel),
        pool.clone(),
        web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Browser(actor),
        web::PortalIdentity::configured(pool),
        Permission::Access,
    )
}

async fn submit(
    app: &Router,
    cookie: &str,
    path: &str,
    body: String,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(format!("{path}?operation={DELETION_STATUS}"))
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?)
}

fn refused(
    key: &SigningKey,
    request: &signer::RequestEnvelope,
    code: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut result =
        signed_result_with_status(key, request, Value::Null, signer::Status::Rejected)?;
    result.error = Some(signer::ResultError {
        code: code.into(),
        message: "refused".into(),
        retryable: false,
    });
    result.signature =
        URL_SAFE_NO_PAD.encode(key.sign(&signer::adm_x1_signing_bytes(&result)?).to_bytes());
    Ok(serde_json::to_value(result)?)
}

#[tokio::test]
async fn postgres_deletion_status_shows_signed_game_answers()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let world = Uuid::now_v7();
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        mut channel,
        app: closed,
        internal: before,
        cookie,
        csrf,
        mut advertised,
        ..
    } = stored_console_fixture_for_world(&world.to_string(), vec![]).await?;
    let subject = subject(&pool, world).await?;
    let schedule = Uuid::now_v7();
    let body = |schedule: &str, case: &str| {
        format!("_csrf={csrf}&schedule_operation_id={schedule}&case_ref={case}")
    };
    let good = body(&schedule.to_string(), CASE);
    let form = format!("operation={DELETION_STATUS}\"");
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'game.player.deletion.status.read' FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING")
        .execute(&pool).await?;

    // Until it is allowlisted nothing is offered or accepted, and an agent
    // that already advertises it still registers.
    assert!(
        !browser_get(&closed, &cookie, &subject.path)
            .await?
            .contains(&form)
    );
    let response = submit(&closed, &cookie, &subject.path, good.clone()).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    advertised.push(json!({"operation":DELETION_STATUS,"version":1}));
    let hello = json!({
        "agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "operations":advertised,"worlds":[subject.world],"nodes":[],"owner_epoch":1,
        "clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    });
    let response = before
        .oneshot(agent_request("hello", hello.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let allowlist = control::Phase2Allowlist::new(vec![DELETION_STATUS.into()])?;
    channel.store = channel.store.with_phase2_allowlist(allowlist.clone());
    let internal = crate::control_http::router_with_phase2(
        pool.clone(),
        true,
        vec![channel.bindings[0].clone()],
        allowlist,
    )?;
    let app = guarded(channel, actor);
    let mut hello = hello;
    hello["owner_epoch"] = json!(2);
    let response = internal
        .clone()
        .oneshot(agent_request("hello", hello)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = browser_get(&app, &cookie, &subject.path).await?;
    assert!(page.contains(&form));
    assert!(!page.contains("id=\"deletion-answer\""));

    // Bad input, a forged token and a missing permission leave no request.
    for bad in [
        body("nope", CASE),
        body(&schedule.to_string(), ""),
        format!("{good}&account_id={}", subject.owner),
    ] {
        let response = submit(&app, &cookie, &subject.path, bad).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let forged = good.replace(&csrf, "forged");
    let response = submit(&app, &cookie, &subject.path, forged).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    for permission in ["game.player.deletion.status.read", "game.player.read"] {
        sqlx::query("DELETE FROM role_permissions WHERE permission=$1 AND role_id=(SELECT id FROM roles WHERE key='platform_admin')")
            .bind(permission).execute(&pool).await?;
        let response = submit(&app, &cookie, &subject.path, good.clone()).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{permission}");
        if permission == "game.player.deletion.status.read" {
            let page = browser_get(&app, &cookie, &subject.path).await?;
            assert!(!page.contains(&form));
        }
        sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,$1 FROM roles WHERE key='platform_admin'")
            .bind(permission).execute(&pool).await?;
    }
    assert!(poll_epoch(&internal, 2).await?.is_empty());

    let now = OffsetDateTime::now_utc().unix_timestamp();
    let pending = json!({
        "lifecycle":"DELETION_PENDING","character_revision":"2","projection_epoch":"1",
        "projection_revision":"2","source_observed_at":now.to_string(),
        "deletion_effective_at":(now + 3600).to_string(),
    });
    let mut overdue = pending.clone();
    overdue["deletion_effective_at"] = json!((now - 60).to_string());
    let mut deleted = overdue.clone();
    deleted["lifecycle"] = json!("DELETED");
    deleted["finalized_at"] = json!((now - 30).to_string());
    deleted["tombstone_ref"] = json!(schedule);
    for (answered, text) in [
        (Ok(pending), "The deletion is scheduled."),
        (Ok(overdue), "the game has not confirmed the deletion"),
        (
            Ok(deleted.clone()),
            "confirmed that the character was deleted",
        ),
        (
            Err("DELETION_SCHEDULE_SUPERSEDED"),
            "This deletion was cancelled.",
        ),
        (Err("SCOPE_DENIED"), "does not recognise this character"),
        (
            Err("DELETION_STATUS_UNAVAILABLE"),
            "cannot confirm the status",
        ),
        (Err("ADM_FORBIDDEN"), "refused the question"),
    ] {
        let response = submit(&app, &cookie, &subject.path, good.clone()).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()["location"].to_str()?.to_owned();
        let [request]: [signer::RequestEnvelope; 1] = poll_epoch(&internal, 2)
            .await?
            .try_into()
            .map_err(|_| missing())?;
        assert_eq!(
            location,
            format!("{}?deletion={}", subject.path, request.request_id)
        );
        assert_eq!(request.request_id, request.admin_operation_id);
        assert_eq!(request.operation, DELETION_STATUS);
        assert!(!request.dry_run);
        assert_eq!(request.actor.permission, "game.player.deletion.status.read");
        assert_eq!(
            serde_json::to_value(&request.target)?,
            json!({"world_id":subject.world,"node_id":null,"character_id":subject.character,
                "account_ref":subject.owner})
        );
        assert_eq!(
            request.params.0,
            json!({"schedule_operation_id":schedule,"case_ref":CASE})
        );
        assert!(
            browser_get(&app, &cookie, &location)
                .await?
                .contains(&format!("href=\"{location}\""))
        );
        let id = request.request_id;
        let answer = match answered {
            Ok(value) => {
                // A tombstone of another schedule is not an answer to this one.
                let mut other = deleted.clone();
                other["tombstone_ref"] = json!(Uuid::now_v7());
                let wrong = signed_result(&agent_key, &request, other)?;
                let response = internal
                    .clone()
                    .oneshot(agent_request("results", serde_json::to_value(wrong)?)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                serde_json::to_value(signed_result(&agent_key, &request, value)?)?
            }
            Err(code) => refused(&agent_key, &request, code)?,
        };
        let response = internal
            .clone()
            .oneshot(agent_request("results", answer)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{text}");
        let html = browser_get(&app, &cookie, &location).await?;
        assert!(html.contains(text), "{text}");
        let viewed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND target=$2 AND action='console.viewed'
             AND request_id=$3",
        )
        .bind(actor)
        .bind(DELETION_STATUS)
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(viewed, 1, "{text}");
        // The answer belongs to this character page only.
        let other = location.replace(&subject.character.to_string(), &Uuid::now_v7().to_string());
        let html = browser_get(&app, &cookie, &other).await?;
        assert!(html.contains("cannot confirm the status"));
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}
