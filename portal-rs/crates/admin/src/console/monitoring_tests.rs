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
            .filter(|key| key.starts_with("report-"))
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
