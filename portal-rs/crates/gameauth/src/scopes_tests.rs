use super::*;
use crate::runtime::tests::{Database, request};
use oteryn_internal_api::{canonical, guard::Identity};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
type TestResult = crate::runtime::tests::TestResult;
// SOURCE: Oteryn/Oteryn-Game@857f15f376907c592bb28d854fccff18a15cdf87
// docs/contracts/OTERYN_GAME_NATIVE_RUNTIME_STATUS_PRODUCER_V1.md §§5,16.1.
const ASSIGN: &str = r#"{"contract_version":1,"operation":"ReportScopeAssignmentV1","assignment_epoch":"1","world_id":"01934f10-7c02-7001-805b-3b1122334401","channel_id":"01934f10-7c03-7001-805b-3b1122334401","ownership_generation":"3","node_identity":"<certificate subject of the assigned node host's runtime-status identity>","assigned_at":"1789999990"}"#;
const REVOKE: &str = include_str!("../tests/fixtures/native-scope-revocation-v1/revocation.json");
const ASSIGN_PATH: &str = "/internal/v1/game-auth/native-scope-assignments";
const REVOKE_PATH: &str = "/internal/v1/game-auth/native-scope-revocations";
const RUNTIME_PATH: &str = "/internal/v1/game-auth/native-runtime-status";
fn publication(revoke: bool) -> Result<Publication, StatusCode> {
    Publication::decode(
        &canonical::decode(if revoke { REVOKE } else { ASSIGN }.as_bytes(), 2048, 2)
            .map_err(|_| bad())?,
        revoke,
    )
}
fn settings(p: &Publication) -> Result<Settings, guard::ConfigError> {
    Ok(Settings {
        enabled: true,
        authorities: vec![Peer {
            name: "authority".into(),
            identity: Identity::san("authority")?,
            scopes: vec![(p.world, p.channel)],
        }],
        nodes: vec![Peer {
            name: publication(false)
                .map_err(|_| guard::ConfigError)?
                .node
                .ok_or(guard::ConfigError)?,
            identity: Identity::san("node")?,
            scopes: vec![(p.world, p.channel)],
        }],
        ..Settings::default()
    })
}
#[test]
fn golden_and_bad_input() -> TestResult {
    assert_eq!(publication(false)?.generation, 3);
    assert_eq!(publication(true)?.generation, 4);
    for (from, to) in [
        ("\"1\"", "\"01\""),
        ("\"3\"", "0"),
        ("1789999990", "9223372036854775808"),
        ("ReportScopeAssignmentV1", "unknown"),
    ] {
        let raw = ASSIGN.replacen(from, to, 1);
        assert!(Publication::decode(&canonical::decode(raw.as_bytes(), 2048, 2)?, false).is_err());
    }
    assert!(Publication::decode(&canonical::decode(REVOKE.as_bytes(), 2048, 2)?, false).is_err());
    assert!(
        canonical::decode(
            ASSIGN
                .replacen("{", "{\"contract_version\":1,", 1)
                .as_bytes(),
            2048,
            2
        )
        .is_err()
    );
    Ok(())
}
#[tokio::test]
async fn long_dns_node_can_publish_scope_and_runtime_status() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let node = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    let raw = |node: &str| {
        ASSIGN.replace(
            "<certificate subject of the assigned node host's runtime-status identity>",
            node,
        )
    };
    for invalid in [format!("{node}d"), format!("{}.test", "a".repeat(64))] {
        assert!(
            Publication::decode(
                &canonical::decode(raw(&invalid).as_bytes(), 2048, 2)?,
                false
            )
            .is_err()
        );
    }
    let p = Publication::decode(&canonical::decode(raw(&node).as_bytes(), 2048, 2)?, false)?;
    let authority =
        serde_json::json!({"authority": [format!("{}/{}", p.world, p.channel)]}).to_string();
    let runtime_node =
        serde_json::json!({(&node): [format!("{}/{}", p.world, p.channel)]}).to_string();
    let lookup = |key: &str| match key {
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED" | "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => {
            Some("true".into())
        }
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" => Some(authority.clone()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(runtime_node.clone()),
        _ => None,
    };
    let scopes: Router = configured_routes(db.pool.clone(), lookup);
    let response = scopes
        .oneshot(request(
            ASSIGN_PATH,
            Some("authority"),
            raw(&node).into_bytes(),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let runtime: Router = runtime::configured_routes(db.pool.clone(), lookup);
    let response = runtime
        .oneshot(request(
            RUNTIME_PATH,
            Some(&node),
            runtime_report(&p, runtime::now()?)?,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let stored: String =
        sqlx::query_scalar("SELECT node_identity FROM native_runtime_status_reports")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(stored, node);
    db.close().await
}

#[tokio::test]
async fn default_off_and_wrong_purpose() -> TestResult {
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unreachable")?;
    let disabled: Router = configured_routes(pool.clone(), |_| None);
    let p = publication(false)?;
    let identities = Arc::new(IdentityMap::new(vec![
        Binding {
            identity: Identity::san("authority")?,
            group: "native-scope-assignments".into(),
        },
        Binding {
            identity: Identity::san("node")?,
            group: "native-runtime-status".into(),
        },
    ])?);
    let app: Router = router(pool, settings(&p)?, identities, Arc::new(NoAudit));
    for (path, body) in [(ASSIGN_PATH, ASSIGN), (REVOKE_PATH, REVOKE)] {
        let request = |identity| request(path, identity, body.as_bytes().to_vec());
        for identity in [None, Some("authority")] {
            assert_eq!(
                disabled.clone().oneshot(request(identity)?).await?.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        let response = app.clone().oneshot(request(Some("node"))?).await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await?
                .is_empty()
        );
    }
    Ok(())
}
fn scope_app(pool: &PgPool, settings: &Settings) -> Result<Router, guard::ConfigError> {
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: Identity::san("authority")?,
        group: "native-scope-assignments".into(),
    }])?);
    Ok(router(
        pool.clone(),
        settings.clone(),
        identities,
        Arc::new(NoAudit),
    ))
}

fn runtime_report(p: &Publication, at: i64) -> Result<Vec<u8>, crate::runtime::tests::TestError> {
    let mut report = crate::runtime::tests::value("1", at)?;
    if let Value::Object(fields) = &mut report {
        for (key, value) in fields {
            match key.as_str() {
                "world_id" => *value = string(p.world),
                "channel_id" => *value = string(p.channel),
                "assignment_epoch" => *value = string(p.epoch),
                "scope_ownership_generation" => *value = string(p.generation),
                _ => {}
            }
        }
    }
    Ok(canonical::encode(&report)?)
}

#[tokio::test]
async fn db_revocation_wire_rejects_invalid_bytes_without_writes() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let p = publication(false)?;
    let settings = settings(&p)?;
    let app = scope_app(&db.pool, &settings)?;
    publish(&db.pool, &settings, "authority", &p, &NoAudit).await?;
    let at = runtime::now()?;
    let report = runtime::Report::decode(&canonical::decode(&runtime_report(&p, at)?, 2048, 2)?)?;
    runtime::ingest(&db.pool, p.node.as_deref().ok_or("missing node")?, &report).await?;

    let snapshot = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT
               (SELECT jsonb_agg(a ORDER BY world_id, channel_id)::text FROM native_scope_assignments a),
               (SELECT jsonb_agg(r ORDER BY world_id, channel_id)::text FROM native_runtime_status_reports r)",
        )
        .fetch_one(&db.pool)
    };
    let before = snapshot().await?;
    let fixtures = include_str!("../tests/fixtures/native-scope-revocation-v1/rejected.jsonl");
    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    for line in fixtures.lines() {
        let (name, body): (String, String) =
            serde_json::from_str(line).map_err(|_| "invalid revocation fixture")?;
        cases.push((name, body.into_bytes()));
    }
    let Value::Object(fields) = canonical::decode(REVOKE.as_bytes(), 2048, 2)? else {
        return Err("expected revocation fixture to be an object".into());
    };
    for (index, (name, _)) in fields.iter().enumerate() {
        let mut removed = fields.clone();
        removed.remove(index);
        cases.push((
            format!("missing {name}"),
            canonical::encode(&Value::Object(removed))?,
        ));
        let mut null = fields.clone();
        null[index].1 = Value::Null;
        cases.push((
            format!("null {name}"),
            canonical::encode(&Value::Object(null))?,
        ));
        if index + 1 < fields.len() {
            let mut swapped = fields.clone();
            swapped.swap(index, index + 1);
            cases.push((
                format!("swap {name} with next member"),
                canonical::encode(&Value::Object(swapped))?,
            ));
        }
    }
    cases.push(("non-UTF-8".into(), [REVOKE.as_bytes(), &[0xff]].concat()));
    for (name, bytes) in cases {
        let response = app
            .clone()
            .oneshot(request(REVOKE_PATH, Some("authority"), bytes)?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        assert!(
            axum::body::to_bytes(response.into_body(), 256)
                .await?
                .is_empty(),
            "{name}"
        );
        assert_eq!(snapshot().await?, before, "{name} changed stored state");
    }
    let response = app
        .clone()
        .oneshot(request(REVOKE_PATH, Some("authority"), vec![b' '; 2049])?)
        .await?;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(snapshot().await?, before);

    let revocation_bytes = |epoch: &str, generation: &str, revoked_at: &str| {
        let mut value = fields.clone();
        for (key, field) in &mut value {
            match key.as_str() {
                "assignment_epoch" => *field = string(epoch),
                "ownership_generation" => *field = string(generation),
                "revoked_at" => *field = string(revoked_at),
                _ => {}
            }
        }
        canonical::encode(&Value::Object(value))
    };
    assert_eq!(revocation_bytes("1", "4", "1790000100")?, REVOKE.as_bytes());
    let cases = [(1, 4, 1790000100), (2, 1, 0)]
        .into_iter()
        .chain((3_u32..=18).map(|epoch| (u64::from(epoch), 2_u64.pow(epoch), i64::from(epoch))))
        .chain([(u64::MAX, u64::MAX, i64::MAX)]);
    for (epoch, generation, revoked_at) in cases {
        let bytes = revocation_bytes(
            &epoch.to_string(),
            &generation.to_string(),
            &revoked_at.to_string(),
        )?;
        let response = app
            .clone()
            .oneshot(request(REVOKE_PATH, Some("authority"), bytes.clone())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 256)
                .await?
                .as_ref(),
            br#"{"contract_version":1,"result":"accepted"}"#
        );
        let (stored_epoch, stored_generation, stored_time): (String, String, i64) = sqlx::query_as(
            "SELECT assignment_epoch::text, ownership_generation::text, revoked_at FROM native_scope_assignments
             WHERE world_id=$1 AND channel_id=$2 AND node_identity IS NULL",
        )
        .bind(p.world)
        .bind(p.channel)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(
            bytes,
            revocation_bytes(&stored_epoch, &stored_generation, &stored_time.to_string())?
        );
    }
    db.close().await
}

#[tokio::test]
async fn db_assignment_revocation_ordering_and_admission_denial() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    let p = publication(false)?;
    let settings = settings(&p)?;
    let scope_app = scope_app(&pool, &settings)?;
    let assignment_request = request(ASSIGN_PATH, Some("authority"), ASSIGN.as_bytes().to_vec())?;
    let response = scope_app.clone().oneshot(assignment_request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 256)
            .await?
            .as_ref(),
        br#"{"contract_version":1,"result":"accepted"}"#
    );

    assert_eq!(
        publish(&pool, &settings, "authority", &p, &NoAudit).await?,
        "accepted"
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &p, &NoAudit).await?,
        "accepted"
    );
    let mut tx = pool.begin().await?;
    assert!(
        allows(
            &mut tx,
            p.world,
            p.channel,
            p.node.as_deref().ok_or("missing node")?,
            1,
            3
        )
        .await?
    );
    tx.commit().await?;
    let mut conflict = p.clone();
    conflict.decided_at += 1;
    assert_eq!(
        publish(&pool, &settings, "authority", &conflict, &NoAudit).await,
        Err(StatusCode::CONFLICT)
    );
    conflict.channel = Uuid::now_v7();
    assert_eq!(
        publish(&pool, &settings, "authority", &conflict, &NoAudit).await,
        Err(StatusCode::UNAUTHORIZED)
    );
    // Exercise the runtime evidence path consumed by admission selection.
    let at = runtime::now()?;
    let runtime_settings = runtime::Settings {
        enabled: true,
        peers: settings.nodes.clone(),
        ..runtime::Settings::default()
    };
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: Identity::san("node")?,
        group: "native-runtime-status".into(),
    }])?);
    let app: Router = runtime::router(pool.clone(), runtime_settings.clone(), identities);
    let report = runtime_report(&p, at)?;
    let old_report = || request(RUNTIME_PATH, Some("node"), report.clone());
    assert_eq!(
        app.clone().oneshot(old_report()?).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        runtime::read(&pool, &runtime_settings, p.world, p.channel, at)
            .await?
            .state,
        runtime::EvidenceState::Fresh
    );
    let r = publication(true)?;
    let response = scope_app
        .oneshot(request(
            REVOKE_PATH,
            Some("authority"),
            REVOKE.as_bytes().to_vec(),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 256)
            .await?
            .as_ref(),
        br#"{"contract_version":1,"result":"accepted"}"#
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &r, &NoAudit).await?,
        "accepted"
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &r, &NoAudit).await?,
        "accepted"
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &p, &NoAudit).await?,
        "superseded"
    );
    let mut tx = pool.begin().await?;
    assert!(
        !allows(
            &mut tx,
            p.world,
            p.channel,
            p.node.as_deref().ok_or("missing node")?,
            1,
            3
        )
        .await?
    );
    tx.commit().await?;
    assert_eq!(
        runtime::read(&pool, &runtime_settings, p.world, p.channel, at)
            .await?
            .state,
        runtime::EvidenceState::Invalid
    );
    assert_eq!(
        app.clone().oneshot(old_report()?).await?.status(),
        StatusCode::CONFLICT
    );
    let revoked_report = request(RUNTIME_PATH, Some("node"), runtime_report(&r, at)?)?;
    assert_eq!(
        app.clone().oneshot(revoked_report).await?.status(),
        StatusCode::CONFLICT
    );
    let mut unknown_node = p.clone();
    unknown_node.node = Some("unknown".into());
    assert_eq!(
        publish(&pool, &settings, "authority", &unknown_node, &NoAudit).await,
        Err(StatusCode::CONFLICT)
    );
    let mut changed_revocation = r.clone();
    changed_revocation.decided_at += 1;
    assert_eq!(
        publish(&pool, &settings, "authority", &changed_revocation, &NoAudit).await,
        Err(StatusCode::CONFLICT)
    );
    let mut same = p.clone();
    same.generation = r.generation;
    assert_eq!(
        publish(&pool, &settings, "authority", &same, &NoAudit).await,
        Err(StatusCode::CONFLICT)
    );
    same.epoch = 2;
    assert_eq!(
        publish(&pool, &settings, "authority", &same, &RefuseAudit).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &r, &NoAudit).await?,
        "accepted"
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &same, &NoAudit).await?,
        "accepted"
    );
    assert_eq!(
        publish(&pool, &settings, "authority", &r, &NoAudit).await?,
        "superseded"
    );
    assert_eq!(
        runtime::read(&pool, &runtime_settings, p.world, p.channel, at)
            .await?
            .state,
        runtime::EvidenceState::Invalid
    );
    assert_eq!(
        app.clone().oneshot(old_report()?).await?.status(),
        StatusCode::CONFLICT
    );
    let new_report = request(RUNTIME_PATH, Some("node"), runtime_report(&same, at)?)?;
    assert_eq!(
        app.clone().oneshot(new_report).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        runtime::read(&pool, &runtime_settings, p.world, p.channel, at)
            .await?
            .state,
        runtime::EvidenceState::Fresh
    );
    pool.close().await;
    assert_eq!(
        app.oneshot(old_report()?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.close().await
}

#[derive(Debug)]
struct RefuseAudit;
impl AuditHook for RefuseAudit {
    fn changed<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: &'a str,
        _: &'a Publication,
    ) -> Pin<Box<dyn Future<Output = Result<(), StatusCode>> + Send + 'a>> {
        Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
    }
}
#[test]
fn configuration_refuses_ambiguous_identity_and_bad_scope() -> TestResult {
    let p = publication(false)?;
    let scopes = format!(r#"["{}/{}"]"#, p.world, p.channel);
    let authority = format!(r#"{{"authority":{scopes}}}"#);
    let node = format!(r#"{{"node":{scopes}}}"#);
    let lookup = |key: &str| match key {
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED" => Some("true".into()),
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" => Some(authority.clone()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(node.clone()),
        _ => None,
    };
    assert!(configuration(lookup).is_some());
    assert!(
        configuration(
            |key| if key == "GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY" {
                Some("authority".into())
            } else {
                lookup(key)
            }
        )
        .is_none()
    );
    assert!(
        configuration(
            |key| if key == "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" {
                Some(authority.clone())
            } else {
                lookup(key)
            }
        )
        .is_none()
    );
    assert!(
        configuration(
            |key| if key == "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" {
                Some(r#"{"authority":["unknown"]}"#.into())
            } else {
                lookup(key)
            }
        )
        .is_none()
    );
    Ok(())
}

#[test]
fn wave2_04_locator_authority_overlap_refuses_both_builders() {
    let peers = format!(
        r#"{{"shared.example.test":["{}/{}"]}}"#,
        crate::runtime::tests::WORLD,
        crate::runtime::tests::CHANNEL
    );
    let lookup = |key: &str| match key {
        "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES"
        | "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES" => Some(peers.clone()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => {
            Some(peers.replace("shared.example.test", "node.example.test"))
        }
        "OTERYN_ENV" => Some("testing".into()),
        crate::admission::PROTOCOL3_ENABLED
        | crate::admission::RECOVERY_ENABLED
        | "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED"
        | "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => Some("true".into()),
        _ => None,
    };
    let isolated = |key: &str| {
        if key == "GAME_AUTH_NATIVE_RECOVERY_LOCATOR_IDENTITIES" {
            Some(peers.replace("shared.example.test", "locator.example.test"))
        } else {
            lookup(key)
        }
    };
    assert!(configuration(isolated).is_some());
    assert!(crate::runtime::configuration(isolated).is_some());
    assert!(configuration(lookup).is_none());
    assert!(crate::runtime::configuration(lookup).is_none());
}

#[tokio::test]
async fn db_disabled_locator_config_preserves_scope_and_runtime_ingress() -> TestResult {
    let db = Database::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let raw = ASSIGN.replace(
        "<certificate subject of the assigned node host's runtime-status identity>",
        "node",
    );
    let assignment = Publication::decode(&canonical::decode(raw.as_bytes(), 2048, 2)?, false)?;
    let scope = format!("{}/{}", assignment.world, assignment.channel);
    let authority = serde_json::json!({"authority": [&scope]}).to_string();
    let node = serde_json::json!({"node": [&scope]}).to_string();
    for (peers, nodes) in [
        ("{", "{}"),
        (authority.as_str(), "{}"),
        (node.as_str(), "{}"),
        (r#"{"locator":[]}"#, "{"),
    ] {
        let lookup = |key: &str| match key {
            "OTERYN_ENV" => Some("testing".into()),
            crate::admission::PROTOCOL3_ENABLED
            | "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_ENABLED"
            | "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => Some("true".into()),
            "GAME_AUTH_NATIVE_SCOPE_ASSIGNMENT_IDENTITIES" => Some(authority.clone()),
            "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(node.clone()),
            crate::locator::IDENTITIES => Some(peers.into()),
            crate::locator::NODES => Some(nodes.into()),
            "GAME_AUTH_NATIVE_EVIDENCE_ENABLED" => Some("true".into()),
            "GAME_AUTH_NATIVE_EVIDENCE_MTLS_CLIENT_IDENTITY" => Some("evidence".into()),
            _ => None,
        };
        assert!(runtime::configured_settings(lookup).enabled);
        let scopes: Router = configured_routes(db.pool.clone(), lookup);
        let runtime: Router = runtime::configured_routes(db.pool.clone(), lookup);
        for (app, path, san, body) in [
            (scopes, ASSIGN_PATH, "authority", raw.as_bytes().to_vec()),
            (
                runtime.clone(),
                RUNTIME_PATH,
                "node",
                runtime_report(&assignment, runtime::now()?)?,
            ),
        ] {
            for (peer, expected) in [
                (Some("stranger"), StatusCode::UNAUTHORIZED),
                (Some(san), StatusCode::OK),
            ] {
                let response = app
                    .clone()
                    .oneshot(request(path, peer, body.clone())?)
                    .await?;
                assert_eq!(response.status(), expected, "{path}, {peers}, {nodes}");
            }
        }
        for (peer, expected) in [
            ("evidence", StatusCode::BAD_REQUEST),
            ("node", StatusCode::UNAUTHORIZED),
        ] {
            assert_eq!(
                runtime
                    .clone()
                    .oneshot(request(
                        "/internal/v1/game-auth/native-evidence",
                        Some(peer),
                        b"{}".to_vec()
                    )?)
                    .await?
                    .status(),
                expected
            );
        }
        assert_eq!(
            runtime
                .oneshot(request(crate::locator::PATH, Some("node"), b"{}".to_vec())?)
                .await?
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let stored: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM native_scope_assignments), (SELECT count(*) FROM native_runtime_status_reports)",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, (1, 1));
    db.close().await
}
