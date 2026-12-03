#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    audit::control_tests::{close, database},
    rbac::Permission,
};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

enum Auditor {
    Full,
    Platform,
    Denied,
}

impl rbac::MutationCheck for Auditor {
    fn check<'a>(
        &'a self,
        _: &'a mut PgConnection,
        _: CheckContext,
        permission: Permission,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), rbac::Error>> + Send + 'a>> {
        Box::pin(async move {
            if matches!(self, Self::Full)
                || permission == Permission::Access
                || (matches!(self, Self::Platform) && permission == Permission::ViewAudit)
            {
                Ok(())
            } else {
                Err(rbac::Error::Denied)
            }
        })
    }
}

#[test]
fn canonical_calendar_day_and_form() {
    assert!(parse_day("2028-02-29").is_ok());
    for value in [
        "2026-02-29",
        "2026-1-01",
        "20261123",
        "2026-11-23 ",
        "0000-01-01",
    ] {
        assert!(matches!(parse_day(value), Err(Error::Invalid)), "{value}");
    }
    assert!(serde_urlencoded::from_str::<ExportForm>("day=2026-11-23&day=2026-11-24").is_err());
    assert!(serde_urlencoded::from_str::<ExportForm>("day=2026-11-23&actor=someone").is_err());
}

#[tokio::test]
async fn daily_evidence_lifecycle() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let (day, second_day, today, expired): (String, String, String, String) = sqlx::query_as(
        "SELECT (utc-1)::text, (utc-2)::text, utc::text, (utc-91)::text
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS utc) dates",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let missing_entry = sqlx::query(
        "INSERT INTO audit_evidence_records (id, day, digest)
         VALUES (uuidv7(), $1::text::date, sha256('fixture'::bytea))",
    )
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap_err();
    assert_eq!(
        missing_entry
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23503")
    );
    let account = Uuid::now_v7();
    let actor = CheckContext::new(account);
    let request = Uuid::now_v7();
    let sql = "INSERT INTO audit_log (actor, action, target, before, after, request_id, created_at)
               VALUES ($1, 'test.action', 'test-target', '{\"private\":true}', '{}', $2,
                       $3::text::date::timestamp AT TIME ZONE 'UTC')
               RETURNING evidence_day::text";
    let assigned: String = sqlx::query_scalar(sql)
        .bind(account)
        .bind(request)
        .bind(&day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(assigned, day);
    assert!(matches!(
        store::export(&pool, &Auditor::Denied, actor, &day, None).await,
        Err(Error::Authorization(rbac::Error::Denied))
    ));
    for invalid_day in [&today, &expired] {
        assert!(matches!(
            store::export(&pool, &Auditor::Full, actor, invalid_day, None).await,
            Err(Error::OutsideWindow)
        ));
    }
    let first = store::export(&pool, &Auditor::Full, actor, &day, None)
        .await
        .unwrap();
    let evidence: Value = serde_json::from_slice(&first).unwrap();
    let entry = &evidence["entries"][0]["record"];
    assert_eq!(entry["actor"], account.to_string());
    assert_eq!(entry["request_id"], request.to_string());
    assert_eq!(entry["actor_kind"], "account");
    assert_eq!(entry["action"], "test.action");
    assert!(entry.get("before").is_none());
    assert_eq!(entry["before_digest"].as_str().unwrap().len(), 64);
    let assigned: String = sqlx::query_scalar(sql)
        .bind(account)
        .bind(Uuid::now_v7())
        .bind(&day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(assigned, today);
    let second = store::export(&pool, &Auditor::Full, actor, &day, None)
        .await
        .unwrap();
    assert_eq!(first, second);

    sqlx::query_scalar::<_, String>(sql)
        .bind(account)
        .bind(Uuid::nil())
        .bind(&second_day)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(matches!(
        store::export(&pool, &Auditor::Full, actor, &second_day, None).await,
        Err(Error::Integrity)
    ));
    close(pool, root, schema).await;
}

#[tokio::test]
async fn daily_evidence_filters_binding_alerts_without_changing_the_seal() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let (_, day) = store::window(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         SELECT action, target, '{}', '{}', uuidv7(), $1::text::date::timestamp AT TIME ZONE 'UTC'
         FROM (VALUES ('test.action','regular'), ($2,'sensitive-binding')) AS entry(action,target)",
    )
    .bind(&day)
    .bind(crate::audit::PLAYERDATA_BINDING_CONFLICT)
    .execute(&pool)
    .await
    .unwrap();
    let actor = CheckContext::new(Uuid::now_v7());
    let restricted = store::export(
        &pool,
        &Auditor::Platform,
        actor,
        &day,
        Some(ExportScope::Visible),
    )
    .await
    .unwrap();
    let filtered: Value = serde_json::from_slice(&restricted).unwrap();
    let entries = filtered["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["sequence"], 1);
    assert_eq!(entries[0]["record"]["target"], "regular");
    assert_eq!(entries[0]["hash"], filtered["head"]);
    let full = store::export(&pool, &Auditor::Full, actor, &day, None)
        .await
        .unwrap();
    let full: Value = serde_json::from_slice(&full).unwrap();
    let entries = full["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| entry["record"]["target"] == "sensitive-binding")
    );
    let seal: (String, i32) = sqlx::query_as(
        "SELECT encode(head,'hex'),entry_count FROM audit_evidence_seals WHERE day=$1::text::date",
    )
    .bind(&day)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(full["head"], seal.0);
    assert_eq!(seal.1, 2);
    assert_ne!(filtered["head"], full["head"]);
    assert_eq!(
        store::export(
            &pool,
            &Auditor::Platform,
            actor,
            &day,
            Some(ExportScope::Visible)
        )
        .await
        .unwrap(),
        restricted
    );
    close(pool, root, schema).await;
}

#[tokio::test]
async fn daily_evidence_accepts_events_with_a_fixed_snapshot() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (today, day): (String, String) = sqlx::query_as(
        "SELECT utc::text, (utc-1)::text
         FROM (SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date AS utc) dates",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    let actor = CheckContext::new(Uuid::now_v7());
    let first = store::export(&pool, &Auditor::Full, actor, &day, None)
        .await
        .unwrap();
    let event: (String, String) = sqlx::query_as(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         VALUES ('test.action', 'test-target', '{}', '{}', uuidv7(),
                 $1::text::date::timestamp AT TIME ZONE 'UTC')
         RETURNING evidence_day::text, ((created_at AT TIME ZONE 'UTC')::date)::text",
    )
    .bind(&day)
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    writer.commit().await.unwrap();
    assert_eq!(event, (today, day.clone()));
    let second = store::export(&pool, &Auditor::Full, actor, &day, None)
        .await
        .unwrap();
    assert_eq!(first, second);
    close(pool, root, schema).await;
}

#[tokio::test]
async fn daily_export_requires_a_matching_seal() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let day: String = sqlx::query_scalar(
        "INSERT INTO audit_evidence_seals (day, head, entry_count)
         VALUES ((clock_timestamp() AT TIME ZONE 'UTC')::date - 1, sha256('fixture'::bytea), 2)
         RETURNING day::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::export(
            &pool,
            &Auditor::Full,
            CheckContext::new(Uuid::now_v7()),
            &day,
            None,
        )
        .await,
        Err(Error::Integrity)
    ));
    close(pool, root, schema).await;
}

#[tokio::test]
async fn oversized_day_remains_unsealed() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let Some((pool, root, schema)) = database().await else {
        return;
    };
    let (_, day) = store::window(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO audit_log (action, target, before, after, request_id, created_at)
         SELECT 'test.action', 'test-target', '{}', '{}', uuidv7(),
                $1::text::date::timestamp AT TIME ZONE 'UTC'
         FROM generate_series(1, 25001)",
    )
    .bind(&day)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::export(
            &pool,
            &Auditor::Full,
            CheckContext::new(Uuid::now_v7()),
            &day,
            None,
        )
        .await,
        Err(Error::Limit)
    ));
    let seals: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_evidence_seals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(seals, 0);
    close(pool, root, schema).await;
}
