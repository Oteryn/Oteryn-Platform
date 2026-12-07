use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture(report: Report, valid: bool) -> Result<Value, Box<dyn std::error::Error>> {
    let stem = match report {
        Report::Analytics(query) => format!("analytics.query.{}", query.id()),
        _ => report.operation().to_owned(),
    };
    let suffix = if valid { "valid" } else { "invalid" };
    let path = format!(
        "{}/src/control/fixtures/admin-control-v1/vectors/phase-2/{stem}-{suffix}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

#[test]
fn report_i18n_keys_have_parity_and_resolve() -> TestResult {
    fn keys(resource: &str) -> std::collections::BTreeSet<&str> {
        resource
            .lines()
            .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
            .filter(|key| key.starts_with("report-") || key.starts_with("adm3-"))
            .collect()
    }
    let en = keys(include_str!("en.ftl"));
    assert_eq!(en, keys(include_str!("pl.ftl")));
    for locale in ["en", "pl"] {
        for key in &en {
            assert!(!text(locale, key).is_empty(), "{locale}: {key}");
        }
        for report in Report::all() {
            assert!(!report.title(locale).is_empty());
            for column in report.table().1.iter().chain(report.filters()) {
                assert!(
                    !field_label(locale, column).is_empty(),
                    "{locale}: {column}"
                );
            }
            let data = fixture(report, true)?;
            let result = ResultTable::new(report, &data["result"], locale)?;
            assert!(!result.rows.is_empty(), "{}", report.id());
        }
    }
    Ok(())
}

struct ReportGrants(Permission);

impl Permissions for ReportGrants {
    async fn check(&self, _: CheckContext, _: Operation) -> Result<(), Error> {
        Err(Error::Denied)
    }

    async fn check_report(&self, _: CheckContext, permission: Permission) -> Result<(), Error> {
        if permission == self.0 {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }
}

#[tokio::test]
async fn report_default_is_disabled_and_exact_scope_is_required() -> TestResult {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let channel =
        StoredChannel::with_phase2_test_config(pool.clone(), control::Phase2Allowlist::default());
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for scope in [
        Permission::GameAnalyticsRead,
        Permission::GameOpsRead,
        Permission::GameOpsLogsRead,
    ] {
        let router = routes(Console {
            enabled: true,
            pool: pool.clone(),
            channel: channel.clone(),
            permissions: ReportGrants(scope),
        })
        .layer(Extension(actor));
        for report in Report::all() {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("{}?lang=en", report.path()))
                        .body(Body::empty())?,
                )
                .await?;
            if scope == report.permission()? {
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 128 * 1024).await?;
                let body = std::str::from_utf8(&body)?;
                assert!(body.contains(">Disabled<"));
                assert!(!body.contains("method=\"post\""));
            } else {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn report_params_pass_pinned_validation_before_signing() -> TestResult {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let allowlist = control::Phase2Allowlist::new(
        Report::all()
            .map(|report| report.operation().to_owned())
            .collect(),
    )?;
    let store = control::Store::new(pool, control::Config { enabled: true })
        .with_phase2_allowlist(allowlist);
    let now = OffsetDateTime::parse("2026-11-05T12:00:00Z", &Rfc3339)?;
    for report in Report::all() {
        let valid = fixture(report, true)?;
        let invalid = fixture(report, false)?;
        let params = &valid["request"]["params"];
        let nested = &params["params"];
        let form = QueryForm {
            range: Some("1h".into()),
            limit: params["limit"]
                .as_u64()
                .or_else(|| nested["limit"].as_u64())
                .map(u16::try_from)
                .transpose()?,
            metric: params["metric"].as_str().map(str::to_owned),
            source: nested["source"].as_str().map(str::to_owned),
            item_type_id: nested["item_type_id"].as_u64().map(|id| id.to_string()),
            npc_type_id: nested["npc_type_id"].as_str().map(str::to_owned),
            level: params["level"].as_str().map(str::to_owned),
            ..QueryForm::default()
        };
        let generated = report.params(&form, now)?;
        assert!(
            store.valid_phase2_query(report.operation(), 1, &generated),
            "{}",
            report.id()
        );
        assert!(!store.valid_phase2_query(report.operation(), 1, &invalid["request"]["params"]));
    }
    Ok(())
}

#[test]
fn report_invalid_pinned_result_is_refused_before_projection() -> TestResult {
    for report in Report::all() {
        let bad = fixture(report, false)?;
        let good = fixture(report, true)?;
        assert!(ResultTable::new(report, &good["result"], "en").is_ok());
        assert!(matches!(
            ResultTable::new(report, &bad["result"], "en"),
            Err(Error::Unavailable)
        ));
    }
    let supply = fixture(Report::Analytics(Analytics::GoldSupply), true)?;
    assert!(
        ResultTable::new(
            Report::Analytics(Analytics::TopWealth),
            &supply["result"],
            "en"
        )
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn adm2_ops_reports_without_game_results_are_unavailable() -> TestResult {
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://unused@localhost/unused")?;
    let allowlist = control::Phase2Allowlist::new(
        Report::all()
            .map(|report| report.operation().to_owned())
            .collect(),
    )?;
    let channel = StoredChannel::with_phase2_test_config(pool.clone(), allowlist);
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    for report in Report::all() {
        let response = routes(Console {
            enabled: true,
            pool: pool.clone(),
            channel: channel.clone(),
            permissions: ReportGrants(report.permission()?),
        })
        .layer(Extension(actor))
        .oneshot(Request::get(format!("{}?lang=en", report.path())).body(Body::empty())?)
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 128 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(">Unavailable<"), "{}", report.id());
        assert!(!html.contains("<table"), "{}", report.id());
    }
    Ok(())
}

#[test]
fn report_analytics_applied_filters_match_every_frozen_query() -> TestResult {
    use crate::control::result_schema::analytics_filters_match;
    for query in Analytics::ALL {
        let fixture = fixture(Report::Analytics(query), true)?;
        let params = &fixture["request"]["params"];
        let mut result = fixture["result"].clone();
        assert!(analytics_filters_match(params, &result), "{}", query.id());
        result["filters"]["from"] = json!("2026-11-05T12:00:00+01:00");
        assert!(analytics_filters_match(params, &result), "{}", query.id());
        for (field, value) in [
            ("from", json!("2026-11-05T11:01:00Z")),
            ("to", json!("2026-11-05T12:01:00Z")),
            ("grain", json!("day")),
            ("params", json!({"unexpected": 1})),
            ("query_id", json!("another_form")),
        ] {
            let mut mismatched = result.clone();
            mismatched["filters"][field] = value;
            assert!(
                !analytics_filters_match(params, &mismatched),
                "{} {field}",
                query.id()
            );
        }
    }
    Ok(())
}

#[test]
fn report_alert_cursor_marks_partial_and_uses_post_continuation() -> TestResult {
    let report = Report::Alerts;
    let fixture = fixture(report, true)?;
    let mut value = fixture["result"].clone();
    let mut page = ReportPage {
        lang: "en",
        title: "Alerts".into(),
        path: report.path(),
        nav: vec![],
        reports: vec![],
        state: "unavailable",
        targets: vec![],
        filters: &[],
        ranges: &[],
        csrf: "fixture".into(),
        poll: None,
        continuation: Some(Uuid::now_v7()),
        last_update: None,
        table: None,
        log_remaining_ms: None,
        logs: false,
        alerts: true,
        price: false,
    };
    value["next_cursor"] = json!("opaque&cursor");
    let now = OffsetDateTime::now_utc();
    page.apply_result(report, &fixture["request"]["params"], &value, now, now);
    assert_eq!(page.state, "report-value-partial");
    let html = page.render()?;
    assert!(html.contains("name=\"continuation\""));
    assert!(html.contains("method=\"post\""));
    assert!(!html.contains("opaque&cursor"));
    value["next_cursor"] = Value::Null;
    page.apply_result(report, &fixture["request"]["params"], &value, now, now);
    assert_eq!(page.state, "fresh");
    Ok(())
}

#[test]
fn legacy_log_poll_rechecks_server_deadline() -> TestResult {
    let report = Report::Logs;
    let fixture = fixture(report, true)?;
    let mut page = ReportPage {
        lang: "en",
        title: "Logs".into(),
        path: report.path(),
        nav: vec![],
        reports: vec![],
        state: "unavailable",
        targets: vec![],
        filters: &[],
        ranges: &[],
        csrf: "fixture".into(),
        poll: Some("/console/reports/logs".into()),
        continuation: None,
        last_update: None,
        table: None,
        log_remaining_ms: None,
        logs: true,
        alerts: false,
        price: false,
    };
    let completed = OffsetDateTime::UNIX_EPOCH;
    let params = &fixture["request"]["params"];
    let result = &fixture["result"];
    let deadline = completed + RECEIPT_FRESHNESS;
    page.apply_result(
        report,
        params,
        result,
        completed,
        deadline - time::Duration::milliseconds(10),
    );
    let fresh = page.render()?;
    assert!(fresh.contains(r#"data-remaining-ms="10""#));
    assert!(fresh.contains("queue_full"));
    for now in [deadline, deadline + time::Duration::seconds(1)] {
        page.apply_result(report, params, result, completed, now);
        let stale = page.render()?;
        assert_eq!(page.state, "stale");
        assert!(!stale.contains("queue_full"));
        assert!(stale.contains("1970-01-01T00:00:00Z"));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_report_unscoped_alert_delivery_view_audit_and_handover() -> TestResult {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use control::{AdvertisedOperation, AgentHello, signer};
    use ed25519_dalek::{Signer, SigningKey};
    use oteryn_internal_api::guard::{Identity, VerifiedClient};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::console::tests::Db::new()
        .await
        .ok_or("PostgreSQL required")?;
    let report = Report::Alerts;
    let allowlist = control::Phase2Allowlist::new(vec![report.operation().into()])?;
    let current = OffsetDateTime::now_utc().unix_timestamp();
    let validity = signer::Validity {
        not_before: current - 60,
        not_after: current + 3600,
    };
    let signer_id = "platform-admin-signer-1";
    let mut keys = signer::KeyRing::new(true);
    keys.add(signer::AdminKey::new(
        signer_id.into(),
        SigningKey::from_bytes(&[4; 32]),
        validity,
    )?)?;
    let keys = Arc::new(keys);
    let result_key = SigningKey::from_bytes(&[5; 32]);
    let identity = Identity::san("urn:test:alerts-worker")?;
    let binding = crate::control_http::AgentBinding {
        agent_id: "worker".into(),
        identity: identity.clone(),
        allowed_worlds: vec!["world-a".into(), "world-b".into()],
        allowed_nodes: vec![],
        result_key: Some((result_key.verifying_key(), validity)),
    };
    let channel = StoredChannel::with_phase2_test_config(db.pool.clone(), allowlist.clone())
        .with_report_test_authority((keys.clone(), signer_id.into()), binding.clone());
    let store = &channel.store;
    let mut agent = AgentHello {
        agent_id: binding.agent_id.clone(),
        build: "test".into(),
        catalog_digest: vec![1; 32],
        advertised_operations: vec![AdvertisedOperation {
            operation: report.operation().into(),
            operation_version: 1,
            kind: control::Kind::Query,
        }],
        served_worlds: binding.allowed_worlds.clone(),
        served_nodes: vec![],
        owner_epoch: 1,
    };
    store.register_agent(&agent).await?;
    assert!(
        channel
            .phase2_targets(report.operation())
            .await?
            .contains(&control::Target::default())
    );

    let fixture = fixture(report, true)?;
    let mut envelope: signer::RequestEnvelope = serde_json::from_value(fixture["request"].clone())?;
    let actor = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    envelope.actor.admin_id = actor.account.to_string();
    envelope.request_id = Uuid::now_v7();
    envelope.admin_operation_id = envelope.request_id;
    let row = store
        .enqueue_phase2(envelope, vec![], &keys, signer_id)
        .await?;
    assert_eq!(row.target.0, control::Target::default());
    sqlx::query("INSERT INTO audit_log (actor, action, target, before, after, request_id)
        VALUES ($1,'console.query.admitted','worker','null',jsonb_build_object('owner_epoch',1),$2)")
        .bind(actor.account).bind(row.request_id).execute(&db.pool).await?;
    let ingress =
        crate::control_http::router_with_phase2(db.pool.clone(), true, vec![binding], allowlist)?;
    let post = |path: &str, body: Value| -> TestResultRequest {
        Ok(Request::post(format!("/internal/v1/admin-control/{path}"))
            .header("content-type", "application/json")
            .extension(
                crate::control_http::VerifiedAgent::from_verified_certificate_cn(
                    "oteryn-admin-agent/worker",
                )
                .map_err(|_| Error::Invalid)?,
            )
            .extension(VerifiedClient::from_verified_tls13_http11(identity.clone()))
            .body(Body::from(body.to_string()))?)
    };
    let response = ingress
        .clone()
        .oneshot(post(
            "channel",
            json!({"agent_id":"worker","owner_epoch":1,"limit":32}),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let delivered: Vec<signer::RequestEnvelope> =
        serde_json::from_slice(&to_bytes(response.into_body(), 100_000).await?)?;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].request_id, row.request_id);

    let mut result = fixture["result"].clone();
    result["next_cursor"] = json!("opaque-next");
    let mut receipt: signer::ResultEnvelope = serde_json::from_value(json!({
        "request_id":row.request_id,"admin_operation_id":row.request_id,"status":"succeeded",
        "error":null,"result":result,"dry_run_preview":null,"game_ledger_id":null,
        "audit_event_ids":[],"effective_revision":null,"progress":null,
        "completed_at":OffsetDateTime::now_utc().format(&Rfc3339)?,
        "agent_id":"worker","agent_build":"test","signature":"",
    }))?;
    let signed_completion = receipt.completed_at.clone().ok_or("missing completion")?;
    receipt.signature = URL_SAFE_NO_PAD.encode(
        result_key
            .sign(&signer::adm_x1_signing_bytes(&receipt)?)
            .to_bytes(),
    );
    let response = ingress
        .oneshot(post("results", serde_json::to_value(receipt)?)?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let app = routes(Console {
        enabled: true,
        pool: db.pool.clone(),
        channel: channel.clone(),
        permissions: ReportGrants(Permission::GameOpsRead),
    })
    .layer(axum::middleware::from_fn_with_state(
        oteryn_web::session::SessionLayer::new(db.pool.clone()),
        oteryn_web::session::middleware,
    ))
    .layer(Extension(actor));
    let request = || {
        Request::get(format!(
            "{}?lang=en&request={}",
            report.path(),
            row.request_id
        ))
        .body(Body::empty())
    };
    for _ in 0..2 {
        let response = app.clone().oneshot(request()?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains("name=\"continuation\""));
        assert!(html.contains(">Partial<"));
        assert_eq!(html.matches("<option value=\"global\">").count(), 1);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='console.viewed'
        AND actor=$1 AND request_id=$2 AND target='alerts'",
    )
    .bind(actor.account)
    .bind(row.request_id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 2);

    let triage = super::super::alert_triage::routes(Console {
        enabled: true,
        pool: db.pool.clone(),
        channel: channel.clone(),
        permissions: ReportGrants(Permission::GameOpsRead),
    })
    .layer(axum::middleware::from_fn_with_state(
        oteryn_web::session::SessionLayer::new(db.pool.clone()),
        oteryn_web::session::middleware,
    ))
    .layer(Extension(actor));
    let response = triage
        .oneshot(Request::get("/console/monitoring/alerts?lang=en").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let listed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log
         WHERE actor=$1 AND action='console.viewed' AND target='adm3-c-alert-scopes'",
    )
    .bind(actor.account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(listed, 1);

    let disabled = super::super::alert_triage::routes(Console {
        enabled: true,
        pool: db.pool.clone(),
        channel: StoredChannel::with_phase2_test_config(
            db.pool.clone(),
            control::Phase2Allowlist::default(),
        ),
        permissions: ReportGrants(Permission::GameOpsRead),
    })
    .layer(Extension(actor));
    let response = disabled
        .oneshot(Request::get("/console/monitoring/alerts?lang=en").body(Body::empty())?)
        .await?;
    let body = to_bytes(response.into_body(), 100_000).await?;
    let html = std::str::from_utf8(&body)?;
    assert!(html.contains(">Unavailable<"));
    assert!(html.contains(&format!(r#"<time datetime="{signed_completion}">"#)));
    assert!(!html.contains("name=\"previous\""));
    assert!(!html.contains("<table"));

    let node_binding = crate::control_http::AgentBinding {
        agent_id: "node-worker".into(),
        identity: Identity::san("urn:test:node-worker")?,
        allowed_worlds: vec![],
        allowed_nodes: vec!["node-a".into()],
        result_key: Some((result_key.verifying_key(), validity)),
    };
    let node_channel = channel
        .clone()
        .with_report_test_authority((keys, signer_id.into()), node_binding);
    store
        .register_agent(&AgentHello {
            agent_id: "node-worker".into(),
            served_worlds: vec![],
            served_nodes: vec!["node-a".into()],
            advertised_operations: vec![AdvertisedOperation {
                operation: "node.get".into(),
                operation_version: 1,
                kind: control::Kind::Query,
            }],
            ..agent.clone()
        })
        .await?;
    let request_id = Uuid::now_v7();
    let stamp: OffsetDateTime = sqlx::query_scalar(
        "UPDATE admin_control_agents
        SET last_seen_at=date_trunc('second', clock_timestamp())-interval '1.5 seconds'
        WHERE agent_id='node-worker' RETURNING last_seen_at",
    )
    .fetch_one(&db.pool)
    .await?;
    let missing = node_channel
        .read(
            actor.account,
            "node-worker",
            Operation::Node,
            Some("node-a"),
            Some(request_id),
        )
        .await?;
    assert!(matches!(missing.status, QueryStatus::Unavailable));
    assert_eq!(missing.last_contact, SystemTime::from(stamp));
    let idle = node_channel
        .read(
            actor.account,
            "node-worker",
            Operation::Node,
            Some("node-a"),
            None,
        )
        .await?;
    assert!(matches!(idle.status, QueryStatus::Pending));
    let now = OffsetDateTime::now_utc();
    store
        .enqueue(&control::NewRequest {
            request_id,
            admin_operation_id: request_id,
            operation: "node.get".into(),
            operation_version: 1,
            kind: control::Kind::Query,
            target: control::Target {
                node_id: Some("node-a".into()),
                ..Default::default()
            },
            params: json!({}),
            params_digest: vec![0; 32],
            dry_run: false,
            risk_class: control::RiskClass::R0,
            actor: actor.account,
            reason: json!({}),
            approvals: vec![],
            issued_at: now,
            expires_at: now + time::Duration::seconds(30),
            nonce: vec![0; 16],
            signer_key_id: signer_id.into(),
            canonical_envelope: vec![1],
            signature: vec![0; 64],
        })
        .await?;
    let claimed = store
        .claim_channel(
            "node-worker",
            1,
            32,
            control::ChannelDelivery {
                worlds: &[],
                nodes: &["node-a".into()],
                validity,
            },
        )
        .await?;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].request_id, request_id);

    agent.agent_id = "replacement".into();
    agent.owner_epoch = 2;
    agent.served_worlds = vec!["world-b".into()];
    store.register_agent(&agent).await?;
    assert!(channel.phase2_targets(report.operation()).await?.is_empty());
    let response = app.oneshot(request()?).await?;
    let html = to_bytes(response.into_body(), 100_000).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains(">Unavailable<"));
    assert!(!html.contains("name=\"continuation\""));
    db.close().await;
    Ok(())
}

type TestResultRequest = Result<Request<Body>, Box<dyn std::error::Error>>;
