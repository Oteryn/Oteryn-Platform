use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use oteryn_characters::{
    badges::{
        Character, Error, Evidence, Facts, Selection, Service,
        feed::{AchievementFeed, EarnedAchievement, FeedView},
    },
    lcfa::Settings,
    profile::authority::Authority,
};
use oteryn_community::{privacy, profiles};
use sqlx::{PgConnection, PgPool};
use tower::ServiceExt;
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const ACHIEVEMENT: &str = "oteryn:achievement/private_evidence";

fn live(
    _: &mut PgConnection,
) -> Pin<Box<dyn Future<Output = std::result::Result<bool, sqlx::Error>> + Send + '_>> {
    Box::pin(async { Ok(true) })
}

// Stand-in for B03's evidence. The real badge service still reads and
// revalidates the persisted selection, including the stored ownership cut.
struct FixtureEvidence;
impl AchievementFeed for FixtureEvidence {
    fn read<'a>(
        &'a self,
        _: Uuid,
        _: Uuid,
        _: &'a str,
        _: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<FeedView, Error>> + Send + 'a>> {
        Box::pin(async {
            Ok(FeedView::Complete {
                catalogue_revision: "fixture-revision".into(),
                updated_at: 1790000000,
                earned: vec![
                    EarnedAchievement {
                        achievement_id: ACHIEVEMENT.into(),
                        name: "Public distinction".into(),
                        featureable: true,
                    },
                    EarnedAchievement {
                        achievement_id: "oteryn:achievement/unselected".into(),
                        name: "Private evidence".into(),
                        featureable: true,
                    },
                ],
            })
        })
    }
}

impl Evidence for FixtureEvidence {
    fn achievement_feed(&self) -> Option<&dyn AchievementFeed> {
        Some(self)
    }

    fn load<'a>(
        &'a self,
        owner: Uuid,
        connection: &'a mut PgConnection,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Facts, Error>> + Send + 'a>> {
        Box::pin(async move {
            let rows: Vec<(Uuid, String, String, bool)> = sqlx::query_as(
                "SELECT c.character_id,c.name,s.projection_revision,NOT (p.hidden OR a.character_profiles_hidden)
                 FROM account_characters c JOIN account_character_snapshots s USING(account_id)
                 JOIN character_profiles p USING(account_id,character_id)
                 JOIN accounts a ON a.id=c.account_id WHERE c.account_id=$1",
            )
            .bind(owner)
            .fetch_all(connection)
            .await?;
            Ok(Facts {
                roster_complete: true,
                badges: vec![("account-age".into(), 7), ("premium".into(), 1)],
                characters: rows
                    .into_iter()
                    .map(|(id, name, ownership, public)| Character {
                        id,
                        owner,
                        name,
                        ownership,
                        public,
                        earned: None,
                    })
                    .collect(),
            })
        })
    }
}

struct Fixture {
    db: PgPool,
    admin: PgPool,
    schema: String,
    owner: Uuid,
    buyer: Uuid,
    world: Uuid,
    selected: Uuid,
    other: Uuid,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let admin = PgPool::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
        let schema = format!("badge_serving_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let db = PgPool::connect_with(
            admin
                .connect_options()
                .as_ref()
                .clone()
                .options([("search_path", schema.as_str())]),
        )
        .await?;
        oteryn_db::migrate(&db).await?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let [owner, buyer, world, selected, other] = [(); 5].map(|()| Uuid::now_v7());
        for account in [owner, buyer] {
            sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'fixture','active','en',now())")
                .bind(account).bind(format!("{account}@example.invalid")).execute(&db).await?;
            sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'badge-test','1','1',$2,$3)")
                .bind(account).bind(now).bind([0u8; 32].as_slice()).execute(&db).await?;
        }
        sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Badge World')")
            .bind(world)
            .execute(&db)
            .await?;
        sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='badge-test',complete_through=$1,observed_at=$1 WHERE id=1")
            .bind(now).execute(&db).await?;
        sqlx::query("UPDATE public_projection_state SET highest_epoch=1")
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload) VALUES('character_profile','',true,1,1,$1,'null')")
            .bind(now).execute(&db).await?;
        for (character, name) in [(selected, "Aldric"), (other, "Bernard")] {
            sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,$4,'AVAILABLE')")
                .bind(owner).bind(character).bind(world).bind(name).execute(&db).await?;
            sqlx::query("INSERT INTO character_profiles(account_id,character_id,hidden) VALUES($1,$2,false)")
                .bind(owner).bind(character).execute(&db).await?;
            sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) VALUES('character_profile',$1,1,1,$2,$3)")
                .bind(character.to_string()).bind(now)
                .bind(serde_json::json!({"profile":[{"world_id":world,"name":name,"level":"42","vocation":1}]}))
                .execute(&db).await?;
        }
        sqlx::query("INSERT INTO achievement_catalogue_revisions(catalogue_revision,source_revision,artifact_sha256,activated_at,activation_id)
            VALUES('sha256:'||repeat('a',64),repeat('b',40),repeat('c',64),now(),1)")
            .execute(&db).await?;
        sqlx::query("INSERT INTO achievement_feed_heads(source_authority,character_id,epoch,revision,observed,body,activation_id)
            VALUES('badge-test',$1,1,1,$2,jsonb_build_array(jsonb_build_object('catalogue_revision','sha256:'||repeat('a',64))),1)")
            .bind(selected).bind(now).execute(&db).await?;
        sqlx::query("INSERT INTO public_character_families_v2_watermarks(family,source_authority,epoch,complete_through)
            VALUES('character_achievements','badge-test',1,$1)")
            .bind(now).execute(&db).await?;
        sqlx::query("INSERT INTO premium_authority(account_id,authority_revision) VALUES($1,1)")
            .bind(owner)
            .execute(&db)
            .await?;
        sqlx::query("INSERT INTO loyalty_state(account_id,loyalty_points,loyalty_revision,computed_at) VALUES($1,37,1,now())")
            .bind(owner).execute(&db).await?;

        let fixture = Self {
            db,
            admin,
            schema,
            owner,
            buyer,
            world,
            selected,
            other,
        };
        fixture
            .badges(true)
            .save_versioned(
                owner,
                &Selection {
                    badges: vec!["account-age".into()],
                    achievements: vec![ACHIEVEMENT.into()],
                    profile: Some(selected),
                    loyalty: Some(selected),
                },
                0,
                live,
            )
            .await?;
        Ok(fixture)
    }

    fn badges(&self, enabled: bool) -> Service<FixtureEvidence> {
        Service {
            pool: self.db.clone(),
            enabled,
            evidence: FixtureEvidence,
        }
    }

    fn privacy(&self) -> privacy::Authority {
        let authority = Authority {
            service: oteryn_characters::profile::Service::new(
                self.db.clone(),
                Settings {
                    enabled: true,
                    environment: oteryn_core::Environment::Testing,
                    source_authority: "badge-test".into(),
                    ..Settings::default()
                },
                true,
            ),
        };
        privacy::Authority::new(self.db.clone(), authority)
    }

    fn app(&self, enabled: bool) -> Router {
        let privacy = Arc::new(self.privacy());
        profiles::router_with_badges(
            self.db.clone(),
            true,
            privacy.clone(),
            self.badges(enabled),
            true,
        )
        .merge(oteryn_community::rankings::router(
            self.db.clone(),
            true,
            privacy,
        ))
    }

    async fn page(&self, path: &str, expected: StatusCode, enabled: bool) -> Result<String> {
        self.page_from(self.app(enabled), path, expected).await
    }

    async fn page_from(&self, app: Router, path: &str, expected: StatusCode) -> Result<String> {
        let peer: std::net::SocketAddr = "192.0.2.10:443".parse()?;
        let response = app
            .oneshot(
                Request::get(path)
                    .extension(ConnectInfo(peer))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected, "{path}");
        if expected == StatusCode::OK {
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-store, private"
            );
        }
        let body = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        for private in [
            ACHIEVEMENT,
            "Private evidence",
            &self.owner.to_string(),
            &self.buyer.to_string(),
        ] {
            assert!(
                !body.contains(private),
                "public response contains private evidence"
            );
        }
        Ok(body)
    }

    async fn hide(&self, hidden: bool) -> Result {
        sqlx::query(
            "UPDATE character_profiles SET hidden=$1 WHERE account_id=$2 AND character_id=$3",
        )
        .bind(hidden)
        .bind(self.owner)
        .bind(self.selected)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    async fn stale_cut(&self) -> Result {
        sqlx::query(
            "UPDATE account_character_snapshots SET projection_revision='2' WHERE account_id=$1",
        )
        .bind(self.owner)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    async fn transfer(&self) -> Result {
        sqlx::query("UPDATE account_characters SET account_id=$1 WHERE character_id=$2")
            .bind(self.buyer)
            .bind(self.selected)
            .execute(&self.db)
            .await?;
        sqlx::query(
            "INSERT INTO character_profiles(account_id,character_id,hidden) VALUES($1,$2,false)",
        )
        .bind(self.buyer)
        .bind(self.selected)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    async fn finish(self) -> Result {
        self.db.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
        Ok(())
    }
}

#[tokio::test]
async fn profile_publishes_only_current_badges_on_the_selected_character() -> Result {
    let fixture = Fixture::new().await?;
    let path = "/en/characters/Aldric";
    let ok = StatusCode::OK;
    let label = "<dt>Account age (whole years)</dt><dd>7</dd>";
    let selected = fixture.page(path, ok, true).await?;
    assert!(selected.contains(label));
    assert!(selected.contains("<li>Public distinction</li>"));
    assert!(!fixture.page(path, ok, false).await?.contains(label));
    assert!(
        !fixture
            .page("/en/characters/Bernard", ok, true)
            .await?
            .contains(label)
    );
    fixture.hide(true).await?;
    assert!(
        !fixture
            .page(path, StatusCode::NOT_FOUND, true)
            .await?
            .contains(label)
    );
    fixture.hide(false).await?;
    fixture.stale_cut().await?;
    assert!(!fixture.page(path, ok, true).await?.contains(label));
    fixture
        .badges(true)
        .save_versioned(
            fixture.owner,
            &Selection {
                badges: vec!["account-age".into()],
                profile: Some(fixture.selected),
                ..Selection::default()
            },
            1,
            live,
        )
        .await?;
    assert!(fixture.page(path, ok, true).await?.contains(label));
    fixture.transfer().await?;
    assert!(!fixture.page(path, ok, true).await?.contains(label));
    fixture.finish().await
}

#[tokio::test]
async fn profile_renders_premium_by_badge_id_in_both_locales() -> Result {
    let fixture = Fixture::new().await?;
    let ok = StatusCode::OK;
    let marker = r#"class="op-badge" data-badge="premium">Premium</span>"#;
    assert!(
        !fixture
            .page("/en/characters/Aldric", ok, true)
            .await?
            .contains(marker)
    );
    fixture
        .badges(true)
        .save_versioned(
            fixture.owner,
            &Selection {
                badges: vec!["account-age".into(), "premium".into()],
                achievements: vec![ACHIEVEMENT.into()],
                profile: Some(fixture.selected),
                loyalty: Some(fixture.selected),
            },
            1,
            live,
        )
        .await?;

    for lang in ["en", "pl"] {
        let html = fixture
            .page(&format!("/{lang}/characters/Aldric"), ok, true)
            .await?;
        assert!(html.contains(marker));
        assert!(!html.contains("<dt>Premium</dt>"));
    }
    assert!(
        !fixture
            .page("/en/characters/Bernard", ok, true)
            .await?
            .contains(marker)
    );
    fixture.finish().await
}

#[tokio::test]
async fn loyalty_ranking_publishes_only_current_world_representatives() -> Result {
    let fixture = Fixture::new().await?;
    let path = format!("/en/rankings/loyalty/{}", fixture.world);
    let ok = StatusCode::OK;
    let initial = fixture.page(&path, ok, true).await?;
    assert!(initial.contains("Aldric"));
    assert!(initial.contains("<td>37</td>"));
    assert!(!initial.contains("Bernard"));
    sqlx::query("INSERT INTO loyalty_stream_state(account_id,spent_premium_days,loyalty_points,platform_revision) VALUES($1,38,39,1)")
        .bind(fixture.owner)
        .execute(&fixture.db)
        .await?;
    let streamed = fixture.page(&path, ok, true).await?;
    assert!(streamed.contains("<td>39</td>"));
    assert!(!streamed.contains("<td>37</td>"));
    fixture.page(&path, StatusCode::NOT_FOUND, false).await?;
    fixture
        .page(
            "/en/rankings/loyalty/invalid",
            StatusCode::BAD_REQUEST,
            true,
        )
        .await?;
    fixture
        .page(
            &format!("/en/rankings/loyalty/{}", Uuid::now_v7()),
            StatusCode::NOT_FOUND,
            true,
        )
        .await?;
    let other_world = Uuid::now_v7();
    sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Other World')")
        .bind(other_world)
        .execute(&fixture.db)
        .await?;
    let other = fixture
        .page(&format!("/pl/rankings/loyalty/{other_world}"), ok, true)
        .await?;
    assert!(other.contains("Ranking lojalności"));
    assert!(!other.contains("Aldric"));
    fixture.hide(true).await?;
    assert!(!fixture.page(&path, ok, true).await?.contains("Aldric"));
    fixture.hide(false).await?;
    fixture.stale_cut().await?;
    assert!(!fixture.page(&path, ok, true).await?.contains("Aldric"));
    fixture
        .badges(true)
        .save_versioned(
            fixture.owner,
            &Selection {
                loyalty: Some(fixture.selected),
                ..Selection::default()
            },
            1,
            live,
        )
        .await?;
    assert!(fixture.page(&path, ok, true).await?.contains("Aldric"));
    fixture.transfer().await?;
    assert!(!fixture.page(&path, ok, true).await?.contains("Aldric"));
    fixture
        .badges(true)
        .save(
            fixture.owner,
            &Selection {
                loyalty: Some(fixture.other),
                ..Selection::default()
            },
            live,
        )
        .await?;
    let updated = fixture.page(&path, ok, true).await?;
    assert!(updated.contains("Bernard"));
    assert!(!updated.contains("Aldric"));
    sqlx::query("UPDATE public_snapshots SET watermark=watermark-60 WHERE family='character_profile' AND is_watermark")
        .execute(&fixture.db)
        .await?;
    let stale = fixture
        .page(&path, StatusCode::SERVICE_UNAVAILABLE, true)
        .await?;
    assert!(!stale.contains("Bernard"));
    fixture.finish().await
}

#[derive(Clone, Copy, Debug)]
enum FeedChange {
    Suppression,
    Replacement,
    Expiration,
}

struct ChangeAfterSelections {
    authority: privacy::Authority,
    db: PgPool,
    calls: AtomicUsize,
    change: FeedChange,
}

impl profiles::Privacy for ChangeAfterSelections {
    fn visible<'a>(&'a self, id: &'a str) -> profiles::DecisionFuture<'a> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 1 {
                // The second privacy check runs after selection names have been read.
                let (statement, subject) = match self.change {
                    FeedChange::Suppression => (
                        "UPDATE achievement_feed_heads SET revision=revision+1, body='[]' WHERE character_id=$1",
                        Some(id.parse::<Uuid>().map_err(|_| profiles::Unavailable)?),
                    ),
                    FeedChange::Replacement => (
                        "UPDATE achievement_feed_heads SET revision=revision+1 WHERE character_id=$1",
                        Some(id.parse::<Uuid>().map_err(|_| profiles::Unavailable)?),
                    ),
                    FeedChange::Expiration => ("SELECT pg_sleep(2)", None),
                };
                if let Some(subject) = subject {
                    let mut tx = self.db.begin().await?;
                    sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR UPDATE")
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query(sqlx::AssertSqlSafe(statement))
                        .bind(subject)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                } else {
                    sqlx::query(sqlx::AssertSqlSafe(statement))
                        .execute(&self.db)
                        .await?;
                }
            }
            self.authority.visible(id).await
        })
    }
}

#[tokio::test]
async fn profile_fences_featured_names_against_head_and_coverage_changes() -> Result {
    let fixture = Fixture::new().await?;
    let path = "/en/characters/Aldric";
    let ok = StatusCode::OK;
    let initial = fixture.page(path, ok, true).await?;
    assert!(initial.contains("<li>Public distinction</li>"));
    let mut stale = Vec::new();
    for change in [
        FeedChange::Suppression,
        FeedChange::Replacement,
        FeedChange::Expiration,
    ] {
        let age = if matches!(change, FeedChange::Expiration) {
            28
        } else {
            0
        };
        let through = time::OffsetDateTime::now_utc().unix_timestamp() - age;
        sqlx::query("UPDATE public_character_families_v2_watermarks SET complete_through=$1")
            .bind(through)
            .execute(&fixture.db)
            .await?;
        sqlx::query("UPDATE achievement_feed_heads SET observed=$1,
            body=jsonb_build_array(jsonb_build_object('catalogue_revision','sha256:'||repeat('a',64)))")
            .bind(through).execute(&fixture.db).await?;
        let privacy = Arc::new(ChangeAfterSelections {
            authority: fixture.privacy(),
            db: fixture.db.clone(),
            calls: AtomicUsize::new(0),
            change,
        });
        let app = profiles::router_with_badges(
            fixture.db.clone(),
            true,
            privacy.clone(),
            fixture.badges(true),
            false,
        );
        let page = fixture.page_from(app, path, ok).await?;
        assert_eq!(privacy.calls.load(Ordering::Relaxed), 2);
        assert!(page.contains("<dt>Account age (whole years)</dt><dd>7</dd>"));
        if page.contains("Public distinction") {
            stale.push(change);
        }
    }
    fixture.finish().await?;
    assert!(
        stale.is_empty(),
        "stale achievement names published after {stale:?}"
    );
    Ok(())
}
