use super::*;
use crate::runtime::tests::{
    CHANNEL, Database, TestError, TestResult, WORLD, identities, request, settings,
};
use axum::{body::to_bytes, http::header};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

// SOURCE: fixtures/event-instances/SOURCE.md.
const ACTIVE: &str = include_str!("fixtures/event-instances/observation-active.json");
const EMPTY: &str = include_str!("fixtures/event-instances/observation-empty.json");
const REPLIES: &str = include_str!("fixtures/event-instances/observation-replies.json");

fn parse(raw: &str) -> Result<Value, TestError> {
    Ok(canonical::decode(
        raw.as_bytes(),
        MAX_BODY_BYTES,
        MAX_JSON_DEPTH,
    )?)
}
fn set(value: &mut Value, key: &str, changed: Value) -> TestResult {
    let Value::Object(members) = value else {
        return Err("object".into());
    };
    members
        .iter_mut()
        .find(|(name, _)| name == key)
        .ok_or("missing member")?
        .1 = changed;
    Ok(())
}
fn first_instance(value: &mut Value) -> Result<&mut Value, TestError> {
    let Value::Object(members) = value else {
        return Err("object".into());
    };
    let Some((_, Value::Array(instances))) = members
        .iter_mut()
        .find(|(name, _)| name == "active_instances")
    else {
        return Err("instances".into());
    };
    Ok(instances.first_mut().ok_or("first instance")?)
}
/// A pinned body for the test scope, observed at `at_ms` under revision 1.
fn observation(raw: &str, at_ms: i64) -> Result<Value, TestError> {
    let mut value = parse(raw)?;
    for (key, member) in [
        ("world_id", string(WORLD)),
        ("channel_id", string(CHANNEL)),
        ("scope_ownership_generation", string(1)),
        ("readiness_source_revision", string(1)),
        ("observed_at_ms", string(at_ms)),
    ] {
        set(&mut value, key, member)?;
    }
    if raw == ACTIVE {
        let instance = first_instance(&mut value)?;
        set(instance, "fired_at_ms", string(at_ms - 1_000))?;
        set(instance, "deadline_ms", string(at_ms + 60_000))?;
    }
    Ok(value)
}
fn report(raw: &str, at_ms: i64) -> Result<Report, TestError> {
    Ok(Report::decode(&observation(raw, at_ms)?)?)
}
/// Refusal statuses of the pinned replies.
fn refusals() -> Result<Vec<u16>, TestError> {
    let Value::Object(replies) = canonical::decode(REPLIES.as_bytes(), 4096, 3)? else {
        return Err("replies".into());
    };
    Ok(replies
        .iter()
        .filter_map(|(status, _)| status.parse().ok())
        .collect())
}
async fn assert_refused(response: Response, status: StatusCode) -> TestResult {
    assert_eq!(response.status(), status);
    assert!(refusals()?.contains(&status.as_u16()));
    assert!(to_bytes(response.into_body(), 1024).await?.is_empty());
    Ok(())
}

/// The database clock, which the reader uses.
async fn clock_ms(db: &Database) -> Result<i64, TestError> {
    Ok(
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&db.pool)
            .await?,
    )
}
async fn publish_status(db: &Database, revision: &str, ready: bool, at_ms: i64) -> TestResult {
    let mut value = runtime::tests::value(revision, at_ms / 1000)?;
    set(&mut value, "ready", Value::Bool(ready))?;
    runtime::ingest(&db.pool, "node", &runtime::Report::decode(&value)?).await?;
    Ok(())
}
async fn seed(db: &Database, at_ms: i64) -> TestResult {
    db.assignments().await?;
    sqlx::query("INSERT INTO game_channels (world_id, channel_id) VALUES ($1, $2)")
        .bind(WORLD.parse::<Uuid>()?)
        .bind(CHANNEL.parse::<Uuid>()?)
        .execute(&db.pool)
        .await?;
    publish_status(db, "1", true, at_ms).await
}
async fn only_view(db: &Database) -> Result<View, TestError> {
    let mut views = read(&db.pool, &settings()?).await?;
    assert_eq!(views.len(), 1);
    let channel = views.pop().ok_or("view")?;
    assert_eq!(channel.world_id.to_string(), WORLD);
    assert_eq!(channel.channel_id.to_string(), CHANNEL);
    Ok(channel.view)
}

#[test]
fn event_instances_decode_the_pinned_game_bodies() -> TestResult {
    let active = Report::decode(&parse(ACTIVE)?)?;
    let [instance] = active.instances.as_slice() else {
        return Err("one instance".into());
    };
    let source = parse(ACTIVE)?;
    assert_eq!(
        active.observed_at_ms.to_string(),
        text(&source, "observed_at_ms")?
    );
    let mut body = source.clone();
    let listed = first_instance(&mut body)?;
    assert_eq!(
        instance.event_definition_id,
        text(listed, "event_definition_id")?
    );
    assert_eq!(
        instance.deadline_ms.to_string(),
        text(listed, "deadline_ms")?
    );
    assert_eq!(active.content.as_bytes(), canonical::encode(&source)?);
    assert!(Report::decode(&parse(EMPTY)?)?.instances.is_empty());
    Ok(())
}

#[test]
fn event_instances_reject_bodies_outside_the_closed_profile() -> TestResult {
    for (field, changed) in [
        ("contract_version", Value::Unsigned(2)),
        ("operation", string("ReportRuntimeStatusV1")),
        ("world_id", string("2A020304-0506-7008-800A-0B0C0D0E0F2A")),
        ("node_id", string("019c0000-0000-4000-8000-000000000004")),
        ("assignment_epoch", string("0")),
        ("scope_ownership_generation", string("01")),
        ("readiness_source_revision", Value::Unsigned(3)),
        ("reset_epoch", string("0")),
        ("observed_at_ms", string("9223372036854775808")),
        ("active_instances", Value::Null),
    ] {
        let mut value = parse(ACTIVE)?;
        set(&mut value, field, changed)?;
        assert!(Report::decode(&value).is_err(), "{field}");
    }
    let observed = text(&parse(ACTIVE)?, "observed_at_ms")?.to_owned();
    for (field, changed) in [
        ("event_instance_id", string("not-a-uuid")),
        ("event_definition_id", string("")),
        ("event_definition_id", string("a".repeat(513))),
        ("event_definition_id", string("raid:<b>")),
        ("bundle_digest", string("0A".repeat(32))),
        ("bundle_digest", string("07".repeat(31))),
        ("fired_at_ms", string("1790000001001")),
        ("deadline_ms", string(observed)),
    ] {
        let mut value = parse(ACTIVE)?;
        set(first_instance(&mut value)?, field, changed)?;
        assert!(Report::decode(&value).is_err(), "{field}");
    }
    let mut extra = parse(EMPTY)?;
    if let Value::Object(members) = &mut extra {
        members.push(("note".into(), string("x")));
    }
    assert!(Report::decode(&extra).is_err());
    Ok(())
}

#[test]
fn event_instances_require_strict_order_and_at_most_32() -> TestResult {
    let mut value = parse(ACTIVE)?;
    let template = first_instance(&mut value)?.clone();
    let listed = |ids: &[u32]| -> Result<Value, TestError> {
        let mut instances = Vec::new();
        for id in ids {
            let mut instance = template.clone();
            set(
                &mut instance,
                "event_instance_id",
                string(format!("35020304-0506-7008-800a-{id:012x}")),
            )?;
            instances.push(instance);
        }
        let mut value = parse(ACTIVE)?;
        set(&mut value, "active_instances", Value::Array(instances))?;
        Ok(value)
    };
    let full: Vec<u32> = (1..=32).collect();
    assert_eq!(Report::decode(&listed(&full)?)?.instances.len(), 32);
    let over: Vec<u32> = (1..=33).collect();
    for ids in [over.as_slice(), &[1, 1], &[2, 1]] {
        assert!(Report::decode(&listed(ids)?).is_err(), "{ids:?}");
    }
    Ok(())
}

#[test]
fn event_instance_view_expires_fifteen_seconds_after_observation() -> TestResult {
    let at = 1_790_000_001_000;
    for (now, uncertainty, observed) in [
        (at, 0, true),
        (at + 14_999, 0, true),
        (at + 15_000, 0, false),
        (at + 13_000, 2_000, false),
        (at - 1, 0, false),
        (at - 1, 2_000, true),
    ] {
        let shown = view(report(EMPTY, at)?, now, uncertainty);
        assert_eq!(
            shown != View::Unavailable,
            observed,
            "{now} with {uncertainty}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn event_instances_route_is_off_by_default_and_refuses_with_empty_bodies() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let scope = format!(r#"{{"node":["{WORLD}/{CHANNEL}"]}}"#);
    let runtime_only = |key: &str| match key {
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => Some("true".to_owned()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(scope.clone()),
        _ => None,
    };
    let event_only = |key: &str| (key == ENABLED).then(|| "true".to_owned());
    assert!(!configured_settings(runtime_only).enabled);
    assert!(!configured_settings(event_only).enabled);
    let both = |key: &str| event_only(key).or_else(|| runtime_only(key));
    assert!(configured_settings(both).enabled);
    for app in [
        runtime::configured_routes::<()>(pool.clone(), runtime_only),
        runtime::configured_routes::<()>(pool.clone(), event_only),
    ] {
        let response = app
            .oneshot(request(PATH, Some("node"), ACTIVE.into())?)
            .await?;
        assert_refused(response, StatusCode::SERVICE_UNAVAILABLE).await?;
    }

    let app: Router = router(pool.clone(), settings()?, identities()?, Arc::default());
    for peer in [None, Some("evidence"), Some("unknown")] {
        let response = app
            .clone()
            .oneshot(request(PATH, peer, ACTIVE.into())?)
            .await?;
        assert_refused(response, StatusCode::UNAUTHORIZED).await?;
    }
    // The pinned scope is not one of this peer's scopes.
    let response = app
        .clone()
        .oneshot(request(PATH, Some("node"), ACTIVE.into())?)
        .await?;
    assert_refused(response, StatusCode::UNAUTHORIZED).await?;
    for body in [
        b"{".to_vec(),
        b"[]".to_vec(),
        b"{\"contract_version\":1,\"contract_version\":1}".to_vec(),
        vec![b' '; MAX_BODY_BYTES + 1],
    ] {
        let response = app
            .clone()
            .oneshot(request(PATH, Some("node"), body)?)
            .await?;
        assert_refused(response, StatusCode::BAD_REQUEST).await?;
    }
    let future = observation(EMPTY, now_ms()? + 60_000)?;
    let response = app
        .oneshot(request(PATH, Some("node"), canonical::encode(&future)?)?)
        .await?;
    assert_refused(response, StatusCode::BAD_REQUEST).await?;

    let mut limited = settings()?;
    limited.requests_per_minute = 1;
    let app: Router = router(pool, limited, identities()?, Arc::default());
    for status in [StatusCode::BAD_REQUEST, StatusCode::TOO_MANY_REQUESTS] {
        let response = app
            .clone()
            .oneshot(request(PATH, Some("node"), b"{}".to_vec())?)
            .await?;
        assert_refused(response, status).await?;
    }
    Ok(())
}

#[tokio::test]
async fn both_observation_routes_spend_one_budget() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let app = runtime::configured_routes::<()>(pool, |key: &str| {
        Some(match key {
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" | ENABLED => "true".to_owned(),
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => {
                format!(r#"{{"node":["{WORLD}/{CHANNEL}"]}}"#)
            }
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_REQUESTS_PER_MINUTE" => "1".to_owned(),
            _ => return None,
        })
    });
    let status = "/internal/v1/game-auth/native-runtime-status";
    for (path, expected) in [
        (status, StatusCode::BAD_REQUEST),
        (PATH, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let response = app
            .clone()
            .oneshot(request(path, Some("node"), b"{}".to_vec())?)
            .await?;
        assert_eq!(response.status(), expected, "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn db_event_instances_acknowledge_order_and_conflicts() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let at = clock_ms(&db).await?;
    seed(&db, at).await?;
    let app: Router = router(db.pool.clone(), settings()?, identities()?, Arc::default());
    let replies = canonical::decode(REPLIES.as_bytes(), 4096, 3)?;
    for (raw, at_ms, outcome) in [
        (ACTIVE, at - 500, "accepted"),
        (ACTIVE, at - 500, "refreshed"),
        (EMPTY, at - 600, "superseded"),
        (EMPTY, at - 400, "accepted"),
    ] {
        let body = canonical::encode(&observation(raw, at_ms)?)?;
        let response = app
            .clone()
            .oneshot(request(PATH, Some("node"), body)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{outcome}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            to_bytes(response.into_body(), 256).await?.to_vec(),
            canonical::encode(replies.get(outcome).ok_or("reply")?)?
        );
    }
    // The same time with another body is refused and leaves the stored view.
    let body = canonical::encode(&observation(ACTIVE, at - 400)?)?;
    let response = app.oneshot(request(PATH, Some("node"), body)?).await?;
    assert_refused(response, StatusCode::CONFLICT).await?;
    assert_eq!(
        only_view(&db).await?,
        View::Observed {
            observed_at_ms: at - 400,
            instances: vec![],
        }
    );
    db.close().await
}

#[tokio::test]
async fn db_event_instances_require_the_current_owner_and_ready_revision() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let at = clock_ms(&db).await?;
    db.assignments().await?;
    let options = settings()?;
    let current = report(ACTIVE, at)?;
    let conflict = Err(StatusCode::CONFLICT);
    // No runtime status yet.
    assert_eq!(ingest(&db.pool, &options, "node", &current).await, conflict);
    publish_status(&db, "1", true, at).await?;
    assert_eq!(
        ingest(&db.pool, &options, "other", &current).await,
        conflict
    );
    for field in [
        "assignment_epoch",
        "scope_ownership_generation",
        "readiness_source_revision",
    ] {
        let mut value = observation(ACTIVE, at)?;
        set(&mut value, field, string(2))?;
        let other = Report::decode(&value)?;
        assert_eq!(
            ingest(&db.pool, &options, "node", &other).await,
            conflict,
            "{field}"
        );
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM native_event_instance_observations")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(stored, 0);
    assert_eq!(
        ingest(&db.pool, &options, "node", &current).await?,
        "accepted"
    );
    publish_status(&db, "2", false, at).await?;
    assert_eq!(ingest(&db.pool, &options, "node", &current).await, conflict);
    db.close().await
}

#[tokio::test]
async fn db_event_instance_view_follows_readiness_and_assignment() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let at = clock_ms(&db).await?;
    seed(&db, at).await?;
    let options = settings()?;
    assert_eq!(only_view(&db).await?, View::Unavailable);
    let observed = report(ACTIVE, at)?;
    ingest(&db.pool, &options, "node", &observed).await?;
    let shown = View::Observed {
        observed_at_ms: at,
        instances: observed.instances.clone(),
    };
    assert_eq!(only_view(&db).await?, shown);
    let disabled = read(&db.pool, &Settings::default()).await?;
    assert!(disabled.iter().all(|c| c.view == View::Unavailable));

    // A new ready revision withdraws the view until Game observes it again.
    publish_status(&db, "2", true, at).await?;
    assert_eq!(only_view(&db).await?, View::Unavailable);
    let mut value = observation(EMPTY, at)?;
    set(&mut value, "readiness_source_revision", string(2))?;
    assert_eq!(
        ingest(&db.pool, &options, "node", &Report::decode(&value)?).await?,
        "accepted"
    );
    assert_eq!(
        only_view(&db).await?,
        View::Observed {
            observed_at_ms: at,
            instances: vec![],
        }
    );
    // Expiry hides the view, and so does losing the assignment.
    for (change, visible) in [
        (
            "UPDATE native_event_instance_observations SET observation_json =
                 replace(observation_json, observed_at_ms::text, (observed_at_ms - 15000)::text)",
            false,
        ),
        (
            "UPDATE native_event_instance_observations SET observation_json =
                 replace(observation_json, (observed_at_ms - 15000)::text, observed_at_ms::text)",
            true,
        ),
        ("DELETE FROM native_scope_assignments", false),
    ] {
        sqlx::query(change).execute(&db.pool).await?;
        let shown = only_view(&db).await?;
        assert_eq!(shown != View::Unavailable, visible, "{change}");
    }
    db.close().await
}
