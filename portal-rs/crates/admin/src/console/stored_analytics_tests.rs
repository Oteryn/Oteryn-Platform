use super::*;
use crate::console::analytics_history::AnalyticsHistory;

const PATH: &str = "/console/analytics/overview";
const QUERY: &str = "analytics.query";
/// The first agent owner serves version 1 alone.
const ECONOMY: i64 = 2;
const EVERYTHING: i64 = 3;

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

async fn post(
    app: &Router,
    cookie: &str,
    body: String,
) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(PATH)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?)
}

/// What Game answers. `None` is a signed refusal. The activity rows follow the
/// pinned schema, because Game publishes no example of them.
fn reply(
    request: &signer::RequestEnvelope,
    epoch: i64,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let params = &request.params.0;
    let id = params["query_id"].as_str().ok_or_else(missing)?;
    let from = &params["from"];
    let to = OffsetDateTime::parse(params["to"].as_str().ok_or_else(missing)?, &Rfc3339)?;
    let step = if params["grain"] == "hour" {
        time::Duration::HOUR
    } else {
        time::Duration::DAY
    };
    let last = (to - step).format(&Rfc3339)?;
    let (rows, completeness) = match id {
        "dau" => return Ok(None),
        "players_online" => (json!([{"bucket": last, "value": "7"}]), "PARTIAL"),
        "queue_drops" => (json!([{"bucket": last, "value": "0"}]), "PARTIAL"),
        "session_length" => (
            json!([{"bucket": last, "value": "90000", "samples": "3",
                "length_bins": ["1", "2", "0", "0", "0"]}]),
            "PARTIAL",
        ),
        "ccu_peak" => (json!([]), "UNKNOWN"),
        "gold_supply" if epoch == EVERYTHING => (json!([]), "UNKNOWN"),
        "gold_supply" => (json!([{"bucket_start": from, "gold": "123456"}]), "PARTIAL"),
        "house_occupancy" => (
            json!([{"bucket_start": from, "occupied": "4", "total": "9"}]),
            "PARTIAL",
        ),
        "top_wealth" => (
            json!([{"rank": 1, "analytics_actor_id": "sample-actor", "gold": "500"}]),
            "PARTIAL",
        ),
        _ => (json!([]), "PARTIAL"),
    };
    let world = request.target.world_id.as_deref().ok_or_else(missing)?;
    let context = if request.operation_version == 2 {
        json!({"world_id": world})
    } else {
        json!({"world_id": world, "world_age_days": 1, "active_characters": null,
            "ruleset_revision": "test-rules", "content_revision": "test-content"})
    };
    Ok(Some(json!({
        "query_id": id, "filters": params, "metric_revision": "test-revision",
        "watermark": (completeness == "PARTIAL").then_some(&last),
        "completeness": completeness, "context": context, "rows": rows,
    })))
}

async fn answer_all(
    internal: &Router,
    key: &SigningKey,
    requests: Vec<signer::RequestEnvelope>,
    epoch: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(requests.len() <= 3, "one slot stays free for other pages");
    for request in requests {
        assert_eq!(request.operation, QUERY);
        assert!(!request.dry_run);
        assert_eq!(request.actor.permission, "game.analytics.read");
        match reply(&request, epoch)? {
            // The pinned v1 envelope schema has no activity results.
            Some(value) if request.operation_version == 2 => {
                let schema: Value = serde_json::from_str(include_str!(
                    "../control/fixtures/analytics-forms/activity.result.schema.json"
                ))?;
                assert!(jsonschema::validator_for(&schema)?.is_valid(&value));
                let result = signed_result(key, &request, value)?;
                let response = internal
                    .clone()
                    .oneshot(agent_request("results", serde_json::to_value(&result)?)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
            }
            Some(value) => answer(internal, key, request, value).await?,
            None => {
                answer_with_status(
                    internal,
                    key,
                    request,
                    Value::Null,
                    signer::Status::Rejected,
                )
                .await?;
            }
        }
    }
    Ok(())
}

async fn serve(
    internal: &Router,
    key: &SigningKey,
    epoch: i64,
) -> Result<std::convert::Infallible, Box<dyn std::error::Error>> {
    loop {
        let requests = poll_epoch(internal, epoch).await?;
        answer_all(internal, key, requests, epoch).await?;
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Runs the refresh while the agent polls and answers.
async fn refresh(
    app: &Router,
    cookie: &str,
    body: &str,
    internal: &Router,
    key: &SigningKey,
    epoch: i64,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = tokio::select! {
        response = post(app, cookie, body.to_owned()) => response?,
        ended = serve(internal, key, epoch) => return Err(format!("the agent stopped: {ended:?}").into()),
    };
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    Ok(response.headers()["location"].to_str()?.to_owned())
}

/// Item states of the newest refresh of the World.
async fn states(
    pool: &PgPool,
    world: &str,
) -> Result<std::collections::BTreeMap<String, String>, sqlx::Error> {
    Ok(sqlx::query_as::<_, (String, String)>(
        "SELECT i.query_id,i.state FROM admin_control_analytics_refresh_items i
         WHERE i.refresh_id=(SELECT id FROM admin_control_analytics_refreshes
             WHERE world_id=$1 ORDER BY created_at DESC LIMIT 1)",
    )
    .bind(world)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect())
}

/// Requests that are not an analytics read of this staff member.
async fn others(pool: &PgPool, actor: Uuid) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM admin_control_requests WHERE operation<>'analytics.query' OR actor<>$1",
    )
    .bind(actor)
    .fetch_one(pool)
    .await
}

fn card<'a>(html: &'a str, form: &str) -> Result<&'a str, std::io::Error> {
    html.split_once(&format!("data-form=\"{form}\""))
        .and_then(|(_, rest)| rest.split("data-form=").next())
        .ok_or_else(missing)
}

#[tokio::test]
async fn postgres_analytics_refresh_stores_and_shows_signed_answers()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let world = Uuid::now_v7().to_string();
    let StoredConsoleFixture {
        root,
        schema,
        pool,
        actor,
        agent_key,
        mut channel,
        app: closed,
        cookie,
        csrf,
        mut advertised,
        ..
    } = stored_console_fixture_for_world(&world, vec![]).await?;
    let page = format!("{PATH}?lang=en&world={world}");
    let body = format!("_csrf={csrf}&lang=en&world={world}&item_type_id=");

    // Without the flag the page does not exist.
    for path in [PATH, "/console/analytics/overview.css"] {
        let response = browser_response(&closed, &cookie, path).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = post(&closed, &cookie, body.clone()).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let allowlist = control::Phase2Allowlist::new(vec![QUERY.into()])?.with_activity(true);
    channel.store = channel.store.with_phase2_allowlist(allowlist.clone());
    let internal = crate::control_http::router_with_phase2(
        pool.clone(),
        true,
        vec![channel.bindings[0].clone()],
        allowlist,
    )?;
    let app = guarded(channel.clone(), actor);
    let worker = AnalyticsHistory {
        pool: pool.clone(),
        channel: Some(channel),
    };

    // The page and the refresh need the analytics grant.
    for path in [page.as_str(), "/console/analytics/overview.css"] {
        let response = browser_response(&app, &cookie, path).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let response = post(&app, &cookie, body.clone()).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'game.analytics.read' FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING")
        .execute(&pool).await?;

    // No agent offers the query yet, so nothing is sent or stored.
    let html = browser_get(&app, &cookie, &format!("{PATH}?lang=en")).await?;
    assert!(html.contains("No World offers analytics"));
    let response = post(&app, &cookie, body.clone()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()["location"],
        format!("{PATH}?lang=en&notice=unavailable")
    );

    let mut hello = json!({
        "agent_id":"agent-a","build_revision":"test-build","catalog_digest":URL_SAFE_NO_PAD.encode([1;32]),
        "worlds":[world],"nodes":[],"clock":OffsetDateTime::now_utc().format(&Rfc3339)?
    });
    advertised.push(json!({"operation":QUERY,"version":1}));
    hello["operations"] = json!(advertised);
    hello["owner_epoch"] = json!(ECONOMY);
    let response = internal
        .clone()
        .oneshot(agent_request("hello", hello.clone())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    // Bad input and a forged token leave no request behind.
    for bad in [
        "from=2026-02-02&to=2026-02-01",
        "from=yesterday",
        "item=-1",
        "world=elsewhere",
        "actor=1",
    ] {
        let response = browser_response(&app, &cookie, &format!("{PATH}?lang=en&{bad}")).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    for (bad, status) in [
        (body.replace(&csrf, "forged"), StatusCode::FORBIDDEN),
        (format!("{body}abc"), StatusCode::BAD_REQUEST),
        (
            format!("{body}&query_id=gold_supply"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = post(&app, &cookie, bad).await?;
        assert_eq!(response.status(), status);
    }
    assert!(poll_epoch(&internal, ECONOMY).await?.is_empty());
    let before = others(&pool, actor).await?;
    let opened: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_control_analytics_refreshes")
        .fetch_one(&pool)
        .await?;
    assert_eq!(opened, 0);

    // An agent without version 2 is asked for the economy forms alone.
    let location = refresh(&app, &cookie, &body, &internal, &agent_key, ECONOMY).await?;
    assert_eq!(location, format!("{PATH}?lang=en&world={world}"));
    let first = states(&pool, &world).await?;
    for activity in [
        "players_online",
        "ccu_peak",
        "dau",
        "session_length",
        "queue_drops",
    ] {
        assert_eq!(first[activity], "skipped", "{activity}");
    }
    assert_eq!(first.values().filter(|state| *state == "stored").count(), 7);
    // A price needs an item type, and no executor counts kills.
    assert!(!first.contains_key("market_price_series"));
    assert!(!first.contains_key("kills_by_creature"));
    let html = browser_get(&app, &cookie, &page).await?;
    assert!(card(&html, "gold_supply")?.contains("123456"));
    assert!(card(&html, "gold_supply")?.contains("Partial coverage is normal"));
    assert!(card(&html, "house_occupancy")?.contains("Occupied houses"));
    assert!(card(&html, "top_wealth")?.contains("sample-actor"));
    assert!(card(&html, "players_online")?.contains("Not offered by the agent"));
    assert!(card(&html, "kills_by_creature")?.contains("Not available"));

    advertised.push(json!({"operation":QUERY,"version":2}));
    hello["operations"] = json!(advertised);
    hello["owner_epoch"] = json!(EVERYTHING);
    let response = internal
        .clone()
        .oneshot(agent_request("hello", hello)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    // The staff member leaves with three queries in flight. The worker keeps their
    // answers and sends nothing itself.
    let in_flight = async {
        loop {
            let sent: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM admin_control_analytics_refresh_items WHERE state='sent'",
            )
            .fetch_one(&pool)
            .await?;
            if sent == 3 {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    };
    tokio::select! {
        response = post(&app, &cookie, body.clone()) => {
            return Err(format!("the refresh ended early: {}", response?.status()).into());
        }
        waited = in_flight => waited?,
    }
    let html = browser_get(&app, &cookie, &page).await?;
    assert!(html.contains("0 / 12"));
    assert!(html.contains("Continue the refresh"));
    let requests = poll_epoch(&internal, EVERYTHING).await?;
    assert_eq!(requests.len(), 3);
    answer_all(&internal, &agent_key, requests, EVERYTHING).await?;
    worker.run().await?;
    let kept = states(&pool, &world).await?;
    assert_eq!(kept["players_online"], "stored");
    assert_eq!(kept["ccu_peak"], "stored");
    assert_eq!(kept["dau"], "refused");
    assert_eq!(kept.values().filter(|state| *state == "waiting").count(), 9);
    assert!(poll_epoch(&internal, EVERYTHING).await?.is_empty());

    // The same person continues the open refresh to its end.
    refresh(&app, &cookie, &body, &internal, &agent_key, EVERYTHING).await?;
    let done = states(&pool, &world).await?;
    assert_eq!(done.len(), 12);
    assert_eq!(done.values().filter(|state| *state == "stored").count(), 11);
    let html = browser_get(&app, &cookie, &page).await?;
    let online = card(&html, "players_online")?;
    assert!(online.contains("data-gap") && online.contains("Partial"));
    let peak = card(&html, "ccu_peak")?;
    assert!(peak.contains("The game has no measurement yet"));
    assert!(peak.contains("No stored figures in this range."));
    assert!(peak.contains("<dd data-frontier>no data</dd>"));
    assert!(!peak.contains("<svg"), "no data is not a zero");
    assert!(card(&html, "queue_drops")?.contains("<circle"));
    assert!(card(&html, "session_length")?.contains("90000 ms (0:01:30)"));
    assert!(card(&html, "dau")?.contains("<code>ADM_FORBIDDEN</code>"));
    // An answer without evidence does not erase the earlier figure.
    assert!(card(&html, "gold_supply")?.contains("123456"));
    let versions: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT DISTINCT operation_version,
             params->>'query_id' IN ('players_online','ccu_peak','dau','session_length','queue_drops')
         FROM admin_control_requests WHERE operation='analytics.query' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(versions, [(1, false), (2, true)]);
    assert_eq!(others(&pool, actor).await?, before);

    // One refresh at a time for a World.
    sqlx::query(
        "WITH other AS (
             INSERT INTO admin_control_analytics_refreshes(actor,world_id,expires_at)
             VALUES(uuidv7(),$1,clock_timestamp()+interval '10 minutes') RETURNING id)
         INSERT INTO admin_control_analytics_refresh_items(refresh_id,query_id,position,params,state)
         SELECT id,'gold_supply',0,'{}'::jsonb,'waiting' FROM other",
    )
    .bind(&world)
    .execute(&pool)
    .await?;
    let response = post(&app, &cookie, body).await?;
    assert_eq!(
        response.headers()["location"],
        format!("{PATH}?lang=en&world={world}&notice=busy")
    );
    assert!(poll_epoch(&internal, EVERYTHING).await?.is_empty());
    assert!(
        browser_get(&app, &cookie, &page)
            .await?
            .contains("started by another staff member")
    );

    // Hourly figures leave after 30 days and daily figures after 400.
    sqlx::query(
        "INSERT INTO admin_control_analytics_buckets(world_id,query_id,grain,bucket,rows,
             request_id,completeness,metric_revision,observed_at)
         SELECT 'retained',form,grain,clock_timestamp()-make_interval(days=>age),
             '[{\"value\":\"1\"}]'::jsonb,uuidv7(),'PARTIAL','test-revision',clock_timestamp()
         FROM (VALUES('players_online','hour',29),('players_online','hour',31),
             ('dau','day',31),('dau','day',399),('dau','day',401)) old(form,grain,age)",
    )
    .execute(&pool)
    .await?;
    worker.run().await?;
    let left: Vec<(String, i64)> = sqlx::query_as(
        "SELECT query_id,count(*) FROM admin_control_analytics_buckets
         WHERE world_id='retained' GROUP BY query_id ORDER BY query_id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        left,
        [("dau".to_owned(), 2), ("players_online".to_owned(), 1)]
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}
