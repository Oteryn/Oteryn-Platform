#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use common::{ALLOW, Access, Database, SignerFixture};
use oteryn_downloads::{
    AccountState, Channel, Downloads, Error, FeatureFlags, RollbackAuthorization, router,
};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

const ON: FeatureFlags = FeatureFlags { downloads: true };

#[tokio::test]
async fn db_upload_is_served_byte_identical_and_history_survives_publication() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let upload = signer.upload(signer.policy(1, "rel-a", 1));
    let publication = downloads
        .publish(&ALLOW, Uuid::now_v7(), upload.clone())
        .await
        .unwrap();
    let app = router(db.pool.clone(), ON);
    for (filename, expected) in &upload.metadata {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/updates/stable/metadata/{filename}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            response.headers()["cache-control"],
            if filename == "timestamp.json" {
                "no-store, no-transform"
            } else {
                "public, max-age=31536000, immutable, no-transform"
            }
        );
        assert_eq!(
            to_bytes(response.into_body(), 2_000_000)
                .await
                .unwrap()
                .as_ref(),
            expected
        );
    }
    for alias in ["root.json", "targets.json", "snapshot.json", "stable.json"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/updates/stable/metadata/{alias}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["cache-control"],
            "no-store, no-transform"
        );
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }
    let hashed_path = format!(
        "{}.channels/stable/policy-v1.json",
        hex::encode(Sha256::digest(&upload.policy))
    );
    for path in [
        "/updates/stable/policy-v1.json".to_owned(),
        format!("/updates/stable/targets/{hashed_path}"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["cache-control"],
            if path.contains("/targets/") {
                "public, max-age=31536000, immutable, no-transform"
            } else {
                "no-store, no-transform"
            }
        );
        assert_eq!(
            to_bytes(response.into_body(), 262144)
                .await
                .unwrap()
                .as_ref(),
            upload.policy
        );
    }
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(2, "rel-b", 2)),
        )
        .await
        .unwrap();
    assert_eq!(
        downloads
            .metadata(Channel::Stable, "1.snapshot.json")
            .await
            .unwrap(),
        upload.metadata["1.snapshot.json"]
    );
    assert_eq!(
        downloads
            .policy(Channel::Stable, Some(&hashed_path))
            .await
            .unwrap(),
        upload.policy
    );
    let previous: Option<Uuid> = sqlx::query_scalar(
        "SELECT previous_publication_id FROM client_releases WHERE policy_revision = 2",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(previous, Some(publication));
    assert!(
        sqlx::query("UPDATE client_releases SET version_display = 'changed'")
            .execute(&db.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM client_releases")
            .execute(&db.pool)
            .await
            .is_err()
    );
    db.close().await;
}

#[tokio::test]
async fn db_bad_signatures_tampering_expiry_and_wrong_channel_are_rejected() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let good = signer.upload(signer.policy(1, "rel-a", 1));
    let mut bad = good.clone();
    let mut timestamp: serde_json::Value =
        serde_json::from_slice(&bad.metadata["timestamp.json"]).unwrap();
    timestamp["signatures"][0]["sig"] = serde_json::Value::String("00".repeat(64));
    bad.metadata.insert(
        "timestamp.json".into(),
        serde_json::to_vec(&timestamp).unwrap(),
    );
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), bad).await,
        Err(Error::Verification)
    ));
    for filename in [
        "1.root.json",
        "1.targets.json",
        "1.stable.json",
        "1.snapshot.json",
        "timestamp.json",
    ] {
        let mut repeated = good.clone();
        let mut envelope: serde_json::Value =
            serde_json::from_slice(&repeated.metadata[filename]).unwrap();
        let mut duplicate = envelope["signatures"][0].clone();
        duplicate["keyid"] = serde_json::json!(duplicate["keyid"].as_str().unwrap().to_uppercase());
        envelope["signatures"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        repeated
            .metadata
            .insert(filename.into(), serde_json::to_vec(&envelope).unwrap());
        assert!(matches!(
            downloads.publish(&ALLOW, Uuid::now_v7(), repeated).await,
            Err(Error::Verification)
        ));
    }
    // Hashes and parent signatures are valid; one delegated key still cannot satisfy a two-key threshold.
    let repeated = signer.duplicate_delegated_threshold(signer.policy(1, "rel-a", 1));
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), repeated).await,
        Err(Error::Verification)
    ));
    let mut tampered = good.clone();
    tampered.policy.push(b' ');
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), tampered).await,
        Err(Error::Verification)
    ));
    let expired = signer.upload_expiring(signer.policy(1, "rel-a", 1), "2000-01-01T00:00:00Z");
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), expired).await,
        Err(Error::Verification)
    ));
    let mut wrong_channel = good.clone();
    wrong_channel.channel = Channel::Beta;
    assert!(matches!(
        downloads
            .publish(&ALLOW, Uuid::now_v7(), wrong_channel)
            .await,
        Err(Error::Invalid(_))
    ));
    let other_signer = SignerFixture::new();
    assert!(matches!(
        downloads
            .publish(
                &ALLOW,
                Uuid::now_v7(),
                other_signer.upload(other_signer.policy(1, "rel-a", 1))
            )
            .await,
        Err(Error::Verification)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM client_releases")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[tokio::test]
async fn db_rollback_needs_new_signed_explicit_policy_and_known_immutable_release() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let first = signer.upload(signer.policy(1, "rel-a", 1));
    downloads
        .publish(&ALLOW, Uuid::now_v7(), first.clone())
        .await
        .unwrap();
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(2, "rel-b", 2)),
        )
        .await
        .unwrap();
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), first).await,
        Err(Error::Conflict)
    ));
    let mut rollback = signer.policy(3, "rel-a", 1);
    assert!(matches!(
        downloads
            .publish(&ALLOW, Uuid::now_v7(), signer.upload(rollback.clone()))
            .await,
        Err(Error::Conflict)
    ));
    rollback.rollback_authorization = RollbackAuthorization::Explicit;
    downloads
        .publish(&ALLOW, Uuid::now_v7(), signer.upload(rollback))
        .await
        .unwrap();
    let policy: oteryn_downloads::UpdaterPolicy =
        serde_json::from_slice(&downloads.policy(Channel::Stable, None).await.unwrap()).unwrap();
    assert_eq!(policy.current_release_id, "rel-a");
    assert_eq!(policy.policy_revision, 3);
    // A fresh version may not reuse a sequence that was already assigned before rollback.
    assert!(matches!(
        downloads
            .publish(
                &ALLOW,
                Uuid::now_v7(),
                signer.upload(signer.policy(4, "rel-c", 2))
            )
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        downloads
            .publish(
                &ALLOW,
                Uuid::now_v7(),
                signer.upload(signer.policy(4, "rel-a", 3))
            )
            .await,
        Err(Error::Conflict)
    ));
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(4, "rel-c", 3)),
        )
        .await
        .unwrap();
    db.close().await;
}

#[tokio::test]
async fn db_account_state_permissions_flags_and_bad_input_fail_closed() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let upload = signer.upload(signer.policy(1, "rel-a", 1));
    for access in [
        Access(AccountState::Inactive, Some(true)),
        Access(AccountState::Unknown, Some(true)),
        Access(AccountState::Ambiguous, Some(true)),
        Access(AccountState::Active, None),
        Access(AccountState::Active, Some(false)),
    ] {
        assert!(matches!(
            downloads
                .publish(&access, Uuid::now_v7(), upload.clone())
                .await,
            Err(Error::Denied)
        ));
    }
    let disabled = Downloads::new(db.pool.clone(), FeatureFlags::default(), signer.roots());
    assert!(matches!(
        disabled
            .publish(&ALLOW, Uuid::now_v7(), upload.clone())
            .await,
        Err(Error::Disabled)
    ));
    let mut bad = upload;
    bad.policy = b"{broken".to_vec();
    assert!(matches!(
        downloads.publish(&ALLOW, Uuid::now_v7(), bad).await,
        Err(Error::Invalid(_))
    ));
    let app = router(db.pool.clone(), ON);
    for (path, status) in [
        ("/updates/stable/policy-v1.json", StatusCode::NOT_FOUND),
        ("/updates/unknown/policy-v1.json", StatusCode::BAD_REQUEST),
        (
            "/updates/stable/targets/channels/beta/policy-v1.json",
            StatusCode::NOT_FOUND,
        ),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            status
        );
    }
    assert_eq!(
        router(db.pool.clone(), FeatureFlags::default())
            .oneshot(
                Request::get("/updates/stable/metadata/timestamp.json")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(matches!(
        downloads.metadata(Channel::Stable, "../root.json").await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM client_channels")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[tokio::test]
async fn db_concurrent_publication_cannot_fork_channel_history() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(1, "rel-a", 1)),
        )
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        downloads.publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(2, "rel-b", 2))
        ),
        downloads.publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(2, "rel-c", 3))
        )
    );
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    assert!(matches!(left, Err(Error::Conflict)) || matches!(right, Err(Error::Conflict)));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM client_releases")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        2
    );
    db.close().await;
}

#[tokio::test]
async fn disabled_surface_does_not_connect_to_database() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolForTest::lazy();
    let response = router(pool, FeatureFlags::default())
        .oneshot(
            Request::get("/updates/stable/policy-v1.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()["cache-control"], "no-store");
}
struct PgPoolForTest;
impl PgPoolForTest {
    fn lazy() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://portal@127.0.0.1:1/unreachable")
            .unwrap()
    }
}

#[test]
fn policy_schema_fixture_and_negative_inputs() {
    let policy: oteryn_downloads::UpdaterPolicy =
        serde_json::from_slice(include_bytes!("fixtures/policy-v1.json")).unwrap();
    policy.validate(Channel::Stable).unwrap();
    let actual: serde_json::Value = serde_json::to_value(&policy).unwrap();
    let expected: serde_json::Value =
        serde_json::from_slice(include_bytes!("fixtures/policy-v1.json")).unwrap();
    assert_eq!(actual, expected);
    for field in [
        "schema_version",
        "policy_revision",
        "current_release_sequence",
        "minimum_supported_release_sequence",
    ] {
        let mut bad = expected.clone();
        bad[field] = serde_json::json!("1");
        assert!(serde_json::from_value::<oteryn_downloads::UpdaterPolicy>(bad).is_err());
    }
    let mut bad = expected.clone();
    bad["unknown"] = serde_json::json!(true);
    assert!(serde_json::from_value::<oteryn_downloads::UpdaterPolicy>(bad).is_err());
    let mut bad = policy.clone();
    bad.minimum_supported_release_sequence = 2;
    assert!(bad.validate(Channel::Stable).is_err());
    let mut bad = policy.clone();
    bad.artifacts[0].target_path = "channels/stable/releases/../client.zip".into();
    assert!(bad.validate(Channel::Stable).is_err());
    let mut bad = policy;
    bad.artifacts.push(bad.artifacts[0].clone());
    assert!(bad.validate(Channel::Stable).is_err());
    assert!(Channel::parse("preview").is_err());
}

#[tokio::test]
async fn db_release_identity_support_floor_and_revocations_cannot_be_rewritten() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(1, "rel-a", 1)),
        )
        .await
        .unwrap();
    let mut support = signer.policy(2, "rel-b", 2);
    support.minimum_supported_release_sequence = 2;
    support.revoked_release_ids.push("rel-a".into());
    support
        .revoked_artifact_targets
        .push("channels/stable/releases/rel-a/windows/x86_64/client.zip".into());
    downloads
        .publish(&ALLOW, Uuid::now_v7(), signer.upload(support.clone()))
        .await
        .unwrap();
    let head = downloads.policy(Channel::Stable, None).await.unwrap();
    // Clearing revocations and lowering the support floor both fail, including when signed.
    assert!(matches!(
        downloads
            .publish(
                &ALLOW,
                Uuid::now_v7(),
                signer.upload(signer.policy(3, "rel-c", 3))
            )
            .await,
        Err(Error::Conflict)
    ));
    support.policy_revision = 3;
    support.artifacts[0].platform = "linux".into();
    support.artifacts[0].target_path =
        "channels/stable/releases/rel-b/linux/x86_64/client.zip".into();
    assert!(matches!(
        downloads
            .publish(&ALLOW, Uuid::now_v7(), signer.upload(support))
            .await,
        Err(Error::Conflict)
    ));
    assert_eq!(downloads.policy(Channel::Stable, None).await.unwrap(), head);
    assert!(matches!(
        downloads.policy(Channel::Beta, None).await,
        Err(Error::NotFound)
    ));
    let mut beta_policy = signer.policy(1, "beta-a", 1);
    beta_policy.channel = Channel::Beta;
    beta_policy.artifacts[0].target_path =
        "channels/beta/releases/beta-a/windows/x86_64/client.zip".into();
    let beta = signer.upload(beta_policy);
    downloads
        .publish(&ALLOW, Uuid::now_v7(), beta.clone())
        .await
        .unwrap();
    assert_eq!(
        downloads.policy(Channel::Beta, None).await.unwrap(),
        beta.policy
    );
    assert_eq!(downloads.policy(Channel::Stable, None).await.unwrap(), head);
    assert!(matches!(
        downloads.metadata(Channel::Stable, "1.beta.json").await,
        Err(Error::NotFound)
    ));

    db.close().await;
}

#[tokio::test]
async fn audit_09_04_history_reads_are_bounded_and_oldest_identity_is_checked() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL is required");
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    for revision in 1..=48 {
        downloads
            .publish(
                &ALLOW,
                Uuid::now_v7(),
                signer.upload(signer.policy(revision, &format!("rel-{revision}"), revision)),
            )
            .await
            .unwrap();
    }
    // Instrument real SQL reads, refusing any history materialization without
    // the one-bundle page bound. The view remains automatically insertable.
    sqlx::raw_sql(
        "ALTER TABLE client_releases RENAME TO history_records;
        CREATE TABLE history_reads (statement text NOT NULL);
        CREATE FUNCTION bounded_history_read() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$
        BEGIN
            IF position('LIMIT 1' in current_query()) = 0 THEN
                RAISE EXCEPTION 'unbounded history read';
            END IF;
            INSERT INTO history_reads VALUES (current_query());
            RETURN true;
        END; $$;
        CREATE VIEW client_releases AS SELECT * FROM history_records WHERE bounded_history_read();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload(signer.policy(49, "rel-49", 49)),
        )
        .await
        .unwrap();
    let pages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM history_reads WHERE statement LIKE '%policy_revision>$2%'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(pages, 48);
    let mut rewrite = signer.policy(50, "rel-1", 1);
    rewrite.rollback_authorization = RollbackAuthorization::Explicit;
    let result = downloads
        .publish(
            &ALLOW,
            Uuid::now_v7(),
            signer.upload_artifact(rewrite, "2099-01-01T00:00:00Z", false, b"changed package"),
        )
        .await;
    assert!(matches!(result, Err(Error::Conflict)), "{result:?}");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM history_records")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 49);
    db.close().await;
    eprintln!(
        "PG audit_09_04_history_reads_are_bounded_and_oldest_identity_is_checked: {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn rejects_mismatched_artifact_path_variant() {
    for (platform, architecture) in [("linux", "x86_64"), ("windows", "x86")] {
        let mut policy: oteryn_downloads::UpdaterPolicy =
            serde_json::from_slice(include_bytes!("fixtures/policy-v1.json")).unwrap();
        policy.artifacts[0].platform = platform.into();
        policy.artifacts[0].architecture = architecture.into();
        assert!(
            matches!(
                policy.validate(Channel::Stable),
                Err(Error::Invalid("artifact"))
            ),
            "accepted mismatched {platform}/{architecture}"
        );
    }
}

#[tokio::test]
async fn rejects_policy_shorter_than_signed_length() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let policy = signer.policy(1, "rel-a", 1);
    let length = serde_json::to_vec_pretty(&policy).unwrap().len() + 1;
    let upload = signer.upload_with_policy_length(
        policy,
        "2099-01-01T00:00:00Z",
        false,
        b"package",
        Some(length),
    );
    let result = downloads.publish(&ALLOW, Uuid::now_v7(), upload).await;
    db.close().await;
    assert!(
        matches!(result, Err(Error::Verification)),
        "short policy passed verification"
    );
}

#[tokio::test]
async fn db_browser_download_uses_the_current_signed_package() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let actor = Uuid::now_v7();
    let mut policy = signer.policy(1, "rel-a", 1);
    policy.current_version_display = "1.0.0 <preview>".to_owned();
    let upload = signer.upload(policy);
    let mut rejected = upload.clone();
    rejected.policy.push(b' ');
    assert!(matches!(
        downloads.publish(&ALLOW, actor, rejected).await,
        Err(Error::Verification)
    ));
    let app = router(db.pool.clone(), ON);
    let get = |uri: &'static str| {
        app.clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
    };
    let response = get("/en/download").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("No verified release"));

    downloads.publish(&ALLOW, actor, upload).await.unwrap();
    let response = get("/en/download").await.unwrap();
    assert_eq!(response.headers()["content-language"], "en");
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("1.0.0 &#60;preview&#62;"));
    assert!(html.contains("/en/download/stable/rel-a/windows/x86_64"));

    let artifact = "/en/download/stable/rel-a/windows/x86_64";
    let response = get(artifact).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let digest = hex::encode(Sha256::digest(b"package"));
    assert_eq!(
        response.headers()["location"],
        format!(
            "https://downloads.oteryn.com/updates/stable/targets/channels/stable/releases/rel-a/windows/x86_64/{digest}.client.zip"
        ),
    );

    for (uri, code) in [
        ("/en/download?channel=preview", StatusCode::BAD_REQUEST),
        (
            "/en/download/stable/bad%20build/windows/x86_64",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/en/download/stable/rel-a/linux/x86_64",
            StatusCode::NOT_FOUND,
        ),
        (
            "/en/download/beta/rel-a/windows/x86_64",
            StatusCode::NOT_FOUND,
        ),
        ("/fr/download", StatusCode::NOT_FOUND),
    ] {
        assert_eq!(get(uri).await.unwrap().status(), code, "{uri}");
    }

    downloads
        .publish(&ALLOW, actor, signer.upload(signer.policy(2, "rel-b", 2)))
        .await
        .unwrap();
    assert_eq!(get(artifact).await.unwrap().status(), StatusCode::NOT_FOUND);
    let disabled = router(db.pool.clone(), FeatureFlags::default());
    let response = disabled
        .oneshot(Request::get(artifact).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    db.close().await;
}

#[tokio::test]
async fn db_platform_alias_lists_only_verified_targets_in_each_locale() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let mut policy = signer.policy(1, "rel-a", 1);
    for (platform, architecture) in [("windows", "arm64"), ("linux", "x86_64")] {
        policy.artifacts.push(oteryn_downloads::Artifact {
            platform: platform.into(),
            architecture: architecture.into(),
            target_path: format!(
                "channels/stable/releases/rel-a/{platform}/{architecture}/client.zip"
            ),
        });
    }
    downloads
        .publish(&ALLOW, Uuid::now_v7(), signer.upload(policy))
        .await
        .unwrap();

    // The platform route takes precedence over the localized channel route.
    let app = router(db.pool.clone(), ON);
    let get = |uri: &str| {
        app.clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
    };
    let mut pages = Vec::new();
    for (lang, label) in [("pl", "Zweryfikowane wydanie"), ("en", "Verified release")] {
        let response = get(&format!("/{lang}/download/windows")).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, 100_000).await.unwrap();
        pages.push((lang, label, parts, body));
    }
    let mut refusals = Vec::new();
    for uri in [
        "/en/download/unknown",
        "/en/download/macos",
        "/en/download/windows?channel=beta",
        "/fr/download/windows",
        "/en/download/stable/rel-a/windows/x86",
    ] {
        refusals.push((uri, get(uri).await.unwrap().status()));
    }
    let disabled = router(db.pool.clone(), FeatureFlags::default())
        .oneshot(
            Request::get("/en/download/windows")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    db.close().await;

    for (lang, label, parts, body) in pages {
        assert_eq!(parts.status, StatusCode::OK, "{lang}");
        assert_eq!(parts.headers["content-language"], lang);
        assert_eq!(parts.headers["cache-control"], "no-store");
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains(label));
        assert!(html.contains("href=\"?channel=beta\""));
        for architecture in ["x86_64", "arm64"] {
            assert!(html.contains(&format!(
                "/{lang}/download/stable/rel-a/windows/{architecture}"
            )));
        }
        assert!(!html.contains("/linux/"));
        assert!(!html.contains("/windows/x86\""));
        assert!(html.contains(&hex::encode(Sha256::digest(b"package"))));
    }
    for (uri, status) in refusals {
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(disabled.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn db_bundle_expiring_during_publication_leaves_the_previous_head_intact() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let actor = Uuid::now_v7();
    let original = signer.upload(signer.policy(1, "rel-a", 1));
    let head = downloads
        .publish(&ALLOW, actor, original.clone())
        .await
        .unwrap();

    // Advance past the signed deadline at insertion, after history and final
    // authorization. Require a live bundle on entry so this tests the switch.
    sqlx::raw_sql(
        "CREATE FUNCTION expire_candidate() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.expires_at <= clock_timestamp() THEN
                RAISE EXCEPTION 'candidate expired before insertion';
            END IF;
            PERFORM pg_sleep_until(NEW.expires_at);
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER expire_candidate BEFORE INSERT ON client_releases
        FOR EACH ROW WHEN (NEW.policy_revision = 2)
        EXECUTE FUNCTION expire_candidate();",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    // Keep the deadline inside the shared three-second mutation budget.
    let expires: String = sqlx::query_scalar(
        r#"SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC' + interval '2500 milliseconds',
                          'YYYY-MM-DD"T"HH24:MI:SS"Z"')"#,
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let candidate = signer.upload_expiring(signer.policy(2, "rel-b", 2), &expires);
    let result = downloads.publish(&ALLOW, actor, candidate).await;
    let current: Uuid = sqlx::query_scalar("SELECT active_publication_id FROM client_channels")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let history: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM client_releases")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    let policy = downloads.policy(Channel::Stable, None).await;
    db.close().await;

    assert!(matches!(result, Err(Error::Verification)), "{result:?}");
    assert_eq!(current, head);
    assert_eq!(history, [head]);
    assert_eq!(policy.unwrap(), original.policy);
}

#[tokio::test]
async fn db_rollback_authorization_can_refresh_a_release_below_the_high_water_mark() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let actor = Uuid::now_v7();
    for (revision, release) in [(1, "rel-a"), (2, "rel-b")] {
        downloads
            .publish(
                &ALLOW,
                actor,
                signer.upload(signer.policy(revision, release, revision)),
            )
            .await
            .unwrap();
    }
    for revision in [3, 4] {
        let mut policy = signer.policy(revision, "rel-a", 1);
        policy.rollback_authorization = RollbackAuthorization::Explicit;
        let refresh = signer.upload(policy);
        downloads
            .publish(&ALLOW, actor, refresh.clone())
            .await
            .unwrap();
        assert_eq!(
            downloads.policy(Channel::Stable, None).await.unwrap(),
            refresh.policy
        );
    }
    let mut invalid = signer.policy(5, "rel-b", 2);
    invalid.rollback_authorization = RollbackAuthorization::Explicit;
    assert!(matches!(
        downloads
            .publish(&ALLOW, actor, signer.upload(invalid))
            .await,
        Err(Error::Conflict)
    ));
    db.close().await;
}

#[tokio::test]
async fn db_same_release_can_remove_only_revoked_artifacts() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let actor = Uuid::now_v7();
    let mut policy = signer.policy(1, "rel-a", 1);
    let windows = policy.artifacts[0].clone();
    let mut linux = windows.clone();
    linux.platform = "linux".into();
    linux.target_path = "channels/stable/releases/rel-a/linux/x86_64/client.zip".into();
    policy.artifacts.push(linux.clone());
    let original = signer.upload(policy.clone());
    downloads
        .publish(&ALLOW, actor, original.clone())
        .await
        .unwrap();

    policy.policy_revision = 2;
    policy.artifacts.remove(0);
    assert!(matches!(
        downloads
            .publish(&ALLOW, actor, signer.upload(policy.clone()))
            .await,
        Err(Error::Conflict)
    ));
    policy
        .revoked_artifact_targets
        .push(windows.target_path.clone());
    let changed_bytes =
        signer.upload_artifact(policy.clone(), "2099-01-01T00:00:00Z", false, b"different");
    assert!(matches!(
        downloads.publish(&ALLOW, actor, changed_bytes).await,
        Err(Error::Conflict)
    ));
    let revoked = signer.upload(policy.clone());
    downloads
        .publish(&ALLOW, actor, revoked.clone())
        .await
        .unwrap();
    assert_eq!(
        downloads.policy(Channel::Stable, None).await.unwrap(),
        revoked.policy
    );
    assert_eq!(
        downloads
            .metadata(Channel::Stable, "1.stable.json")
            .await
            .unwrap(),
        original.metadata["1.stable.json"]
    );

    let app = router(db.pool.clone(), ON);
    for path in ["/en/download", "/en/download/stable", "/en/download/linux"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 100_000).await.unwrap();
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("/en/download/stable/rel-a/linux/x86_64"));
        assert!(!html.contains("/en/download/stable/rel-a/windows/x86_64"));
    }
    for path in [
        "/en/download/windows",
        "/en/download/stable/rel-a/windows/x86_64",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    policy.policy_revision = 3;
    let mut replacement = linux.clone();
    replacement.target_path = linux.target_path.replace("client.zip", "replacement.zip");
    let mut rewritten = policy.clone();
    rewritten.revoked_artifact_targets.push(linux.target_path);
    rewritten.artifacts = vec![replacement];
    assert!(matches!(
        downloads
            .publish(&ALLOW, actor, signer.upload(rewritten))
            .await,
        Err(Error::Conflict)
    ));
    let mut restored = policy.clone();
    restored.artifacts.push(windows);
    assert!(matches!(
        downloads
            .publish(&ALLOW, actor, signer.upload(restored))
            .await,
        Err(Error::Invalid("artifact"))
    ));
    downloads
        .publish(&ALLOW, actor, signer.upload(policy))
        .await
        .unwrap();
    db.close().await;
}

#[tokio::test]
async fn db_sixteen_root_rotations_are_allowed_but_gaps_and_extra_roots_are_refused() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let actor = Uuid::now_v7();
    let mut upload = signer.upload(signer.policy(1, "rel-a", 1));
    signer.add_root_rotations(&mut upload, 16);
    let mut missing = upload.clone();
    missing.metadata.remove("8.root.json");
    assert!(downloads.publish(&ALLOW, actor, missing).await.is_err());
    let mut excess = upload.clone();
    signer.add_root_rotations(&mut excess, 17);
    assert!(matches!(
        downloads.publish(&ALLOW, actor, excess).await,
        Err(Error::Verification)
    ));
    let root = upload.metadata["17.root.json"].clone();
    downloads.publish(&ALLOW, actor, upload).await.unwrap();
    assert_eq!(
        downloads
            .metadata(Channel::Stable, "root.json")
            .await
            .unwrap(),
        root
    );
    db.close().await;
}

#[tokio::test]
async fn db_download_aliases_follow_current_packages_and_expiry() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let signer = SignerFixture::new();
    let downloads = Downloads::new(db.pool.clone(), ON, signer.roots());
    let app = router(db.pool.clone(), ON);
    let get = |path: &str| {
        app.clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
    };
    let digest = hex::encode(Sha256::digest(b"package"));
    for channel in [Channel::Stable, Channel::Beta] {
        let name = channel.as_str();
        let mut policy = signer.policy(1, "rel-a", 1);
        policy.channel = channel;
        policy.artifacts[0].target_path =
            format!("channels/{name}/releases/rel-a/windows/x86_64/client.zip");
        let path = format!("/en/download/{name}");
        let empty = get(&path).await.unwrap();
        assert_eq!(empty.status(), StatusCode::NOT_FOUND);
        assert_eq!(empty.headers()["cache-control"], "no-store");
        assert_eq!(
            get(&format!("{path}?channel=stable"))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        downloads
            .publish(&ALLOW, Uuid::now_v7(), signer.upload(policy))
            .await
            .unwrap();
        for (lang, size) in [("en", "Download size 7 bytes"), ("pl", "Rozmiar pliku 7 B")] {
            let package = format!("/{lang}/download/{name}/rel-a/windows/x86_64");
            for suffix in [
                format!("?channel={name}"),
                format!("/{name}"),
                format!("/windows?channel={name}"),
            ] {
                let page = get(&format!("/{lang}/download{suffix}")).await.unwrap();
                assert_eq!(page.status(), StatusCode::OK);
                assert_eq!(page.headers()["cache-control"], "no-store");
                assert_eq!(page.headers()["content-language"], lang);
                let body = to_bytes(page.into_body(), 100_000).await.unwrap();
                let html = String::from_utf8_lossy(&body);
                assert!(html.contains(&format!("href=\"{package}\"")));
                assert!(html.contains(size));
                assert!(html.contains(&format!("<code>{digest}</code>")));
                assert!(!html.contains("https://downloads.oteryn.com/updates/"));
            }
            let (a, b) = tokio::join!(get(&package), get(&package));
            for response in [a.unwrap(), b.unwrap()] {
                assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
                assert_eq!(
                    response.headers()["location"],
                    format!(
                        "https://downloads.oteryn.com/updates/{name}/targets/channels/{name}/releases/rel-a/windows/x86_64/{digest}.client.zip"
                    )
                );
            }
        }
    }
    sqlx::raw_sql("WITH expired AS (
        INSERT INTO client_releases(id,channel_id,policy_revision,release_id,release_sequence,version_display,
            policy,policy_file,metadata,versions,artifacts,expires_at,published_by)
        SELECT uuidv7(), channel_id,2,release_id,release_sequence,version_display,
            policy,policy_file,metadata,versions,artifacts,now(),published_by FROM client_releases
        RETURNING id, channel_id)
        UPDATE client_channels c SET active_publication_id=e.id FROM expired e WHERE e.channel_id=c.id")
        .execute(&db.pool).await.unwrap();
    for path in [
        "/en/download/stable",
        "/pl/download/beta",
        "/en/download/windows",
        "/en/download/stable/rel-a/windows/x86_64",
    ] {
        assert_eq!(get(path).await.unwrap().status(), StatusCode::NOT_FOUND);
    }
    let response = get("/en/download").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("No verified release"));
    db.close().await;
}
