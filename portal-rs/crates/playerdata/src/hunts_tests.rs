use super::*;

fn fixture() -> Session {
    Session {
        session_id: Uuid::now_v7(),
        character_id: Uuid::now_v7(),
        started_at: 100,
        ended_at: 160,
        duration_seconds: 60,
        experience_gained: 100,
        experience_lost: 5,
        places: BTreeMap::from([("place:cave".into(), 60)]),
        loot: BTreeMap::from([("item:ruby".into(), 3)]),
        supplies: BTreeMap::new(),
        damage_dealt: vec![Damage {
            damage_type_key: "damage:physical".into(),
            source_kind: Source::SelfActor,
            source_key: None,
            amount: 10,
        }],
        damage_taken: vec![],
        healing_done: 1,
        healing_received: 2,
        monsters_killed: BTreeMap::from([("monster:rat".into(), 1)]),
        party: None,
    }
}
struct Prices;
impl Pricing for Prices {
    fn quote(&self, _: &str, _: Uuid) -> Option<Quote> {
        Some(Quote {
            unit_gold: 101,
            provenance: "fixture:npc-v1".into(),
        })
    }
}
#[test]
fn rates_valuation_and_unknown_prices() -> Result<(), Error> {
    let mut s = fixture();
    s.validate()?;
    assert_eq!(s.experience_per_hour(), Some(6000));
    assert_eq!(valuation(&s, &Prices).map(|v| v.balance), Some(303));
    assert!(valuation(&s, &Unpriced).is_none());
    s.duration_seconds = 0;
    s.places.clear();
    assert_eq!(s.experience_per_hour(), None);
    assert_eq!(valuation(&s, &Prices).and_then(|v| v.profit_per_hour), None);
    Ok(())
}
#[test]
fn bad_facts_fail_closed() {
    let mut s = fixture();
    s.experience_gained = -1;
    assert_eq!(s.validate(), Err(Error::Invalid));
    let mut s = fixture();
    s.places.clear();
    assert_eq!(s.validate(), Err(Error::Invalid));
    let mut s = fixture();
    s.damage_dealt[0].source_key = Some("player:private".into());
    assert_eq!(s.validate(), Err(Error::Invalid));
    assert!(serde_json::from_value::<Session>(serde_json::json!({"unexpected":true})).is_err());
}
#[test]
fn split_preserves_gold_and_never_duplicates_subject_loot() -> Result<(), Error> {
    let mut s = fixture();
    s.party = Some(Party {
        party_id: Uuid::now_v7(),
        subject_slot: 0,
        members: BTreeMap::from([(0, s.loot.clone()), (1, BTreeMap::new())]),
    });
    let enabled = Flags {
        read: true,
        party: true,
    };
    assert_eq!(
        split_loot(&s, enabled, &Prices)?,
        vec![Transfer {
            from_slot: 0,
            to_slot: 1,
            gold: 151
        }]
    );
    assert_eq!(
        split_loot(&s, Flags::default(), &Prices),
        Err(Error::Unavailable)
    );
    assert_eq!(split_loot(&s, enabled, &Unpriced), Err(Error::Unavailable));
    if let Some(party) = s.party.as_mut() {
        party.members.insert(0, BTreeMap::new());
    }
    assert_eq!(s.validate(), Err(Error::Invalid));
    Ok(())
}
#[test]
fn comparisons_reject_duplicates_and_filters_reject_bad_input() -> Result<(), Error> {
    let a = fixture();
    let mut b = fixture();
    b.duration_seconds = 30;
    b.places.insert("place:cave".into(), 30);
    assert_eq!(
        compare(&[a.clone(), b], &Prices)?.experience_per_hour,
        vec![Some(6000), Some(12000)]
    );
    assert_eq!(compare(&[a.clone(), a], &Prices), Err(Error::Invalid));
    assert_eq!(
        Filter {
            from: Some(10),
            until: Some(9),
            ..Filter::default()
        }
        .validate(),
        Err(Error::Invalid)
    );
    assert_eq!(
        Filter {
            place: Some("<script>".into()),
            ..Filter::default()
        }
        .validate(),
        Err(Error::Invalid)
    );
    Ok(())
}

async fn isolated_database() -> Result<Option<(sqlx::PgPool, String)>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL hunt test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(None);
    };
    // SQL identifiers use only this generated prefix and UUID hexadecimal digits.
    let schema = format!("t73_{}", Uuid::now_v7().simple());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await?;
    Ok(Some((pool, schema)))
}
async fn database() -> Result<Option<(sqlx::PgPool, String)>, Box<dyn std::error::Error>> {
    let Some((pool, schema)) = isolated_database().await? else {
        return Ok(None);
    };
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105230109_t73_hunts.sql"
    ))
    .execute(&pool)
    .await?;
    Ok(Some((pool, schema)))
}
async fn cleanup(pool: &sqlx::PgPool, schema: &str) -> Result<(), sqlx::Error> {
    oteryn_db::test_support::drop_fixture_schema(pool, schema).await?;
    pool.close().await;
    Ok(())
}
#[tokio::test]
async fn postgres_owner_list_detail_filters_and_refusal() -> Result<(), Box<dyn std::error::Error>>
{
    let Some((pool, schema)) = database().await? else {
        return Ok(());
    };
    let repo = store::Repository::new(
        pool.clone(),
        Flags {
            read: true,
            party: false,
        },
    );
    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let permit = Permit::from_verified_journal(owner, Uuid::now_v7(), 1, 200)?;
    let s = fixture();
    repo.project(&permit, &s, 300).await?;
    repo.project(&permit, &s, 300).await?;
    assert_eq!(repo.detail(owner, 200, s.session_id).await?, s);
    assert_eq!(
        repo.detail(other, 200, s.session_id).await,
        Err(Error::NotFound)
    );
    assert!(repo.list(other, 200, &Filter::default()).await?.is_empty());
    assert_eq!(repo.list(owner, 200, &Filter::default()).await?.len(), 1);
    assert!(
        repo.list(
            owner,
            200,
            &Filter {
                place: Some("place:other".into()),
                ..Filter::default()
            }
        )
        .await?
        .is_empty()
    );
    assert!(
        repo.list(
            owner,
            200,
            &Filter {
                party: Some(true),
                ..Filter::default()
            }
        )
        .await?
        .is_empty()
    );
    assert!(
        repo.list(
            owner,
            200,
            &Filter {
                from: Some(101),
                ..Filter::default()
            }
        )
        .await?
        .is_empty()
    );
    assert!(
        repo.list(
            owner,
            200,
            &Filter {
                character: Some(Uuid::now_v7()),
                ..Filter::default()
            }
        )
        .await?
        .is_empty()
    );
    assert_eq!(
        repo.detail(owner, 300, s.session_id).await,
        Err(Error::NotFound)
    );
    cleanup(&pool, &schema).await?;
    Ok(())
}
#[tokio::test]
async fn postgres_conflicts_revocation_and_missing_evidence_deny()
-> Result<(), Box<dyn std::error::Error>> {
    let Some((pool, schema)) = database().await? else {
        return Ok(());
    };
    let repo = store::Repository::new(
        pool.clone(),
        Flags {
            read: true,
            party: false,
        },
    );
    let owner = Uuid::now_v7();
    let permit = Permit::from_verified_journal(owner, Uuid::now_v7(), 1, 200)?;
    let s = fixture();
    repo.project(&permit, &s, 300).await?;
    let mut changed = s.clone();
    changed.experience_gained += 1;
    assert_eq!(
        repo.project(&permit, &changed, 300).await,
        Err(Error::Invalid)
    );
    assert_eq!(
        repo.detail(owner, 200, s.session_id).await,
        Err(Error::NotFound)
    );
    // A separate session isolates the completeness and revision fences.
    let s = fixture();
    repo.project(&permit, &s, 300).await?;
    sqlx::query("UPDATE pd_hunt_access SET complete=false")
        .execute(&pool)
        .await?;
    assert_eq!(
        repo.detail(owner, 200, s.session_id).await,
        Err(Error::NotFound)
    );
    sqlx::query("UPDATE pd_hunt_access SET complete=true, character_revision=2")
        .execute(&pool)
        .await?;
    assert_eq!(
        repo.detail(owner, 200, s.session_id).await,
        Err(Error::NotFound)
    );
    sqlx::query("UPDATE pd_hunt_access SET character_revision=1")
        .execute(&pool)
        .await?;
    repo.revoke(owner, s.session_id).await?;
    repo.project(&permit, &s, 300).await?;
    assert_eq!(
        repo.detail(owner, 200, s.session_id).await,
        Err(Error::NotFound)
    );
    assert!(repo.list(owner, 200, &Filter::default()).await?.is_empty());
    cleanup(&pool, &schema).await?;
    Ok(())
}
#[tokio::test]
async fn postgres_disabled_and_bad_input_do_not_persist() -> Result<(), Box<dyn std::error::Error>>
{
    let Some((pool, schema)) = database().await? else {
        return Ok(());
    };
    let permit = Permit::from_verified_journal(Uuid::now_v7(), Uuid::now_v7(), 1, 200)?;
    let mut s = fixture();
    let disabled = store::Repository::new(pool.clone(), Flags::default());
    assert_eq!(
        disabled.project(&permit, &s, 300).await,
        Err(Error::Unavailable)
    );
    assert_eq!(
        disabled.list(permit.account, 200, &Filter::default()).await,
        Err(Error::Unavailable)
    );
    let repo = store::Repository::new(
        pool.clone(),
        Flags {
            read: true,
            party: false,
        },
    );
    s.duration_seconds = -1;
    assert_eq!(repo.project(&permit, &s, 300).await, Err(Error::Invalid));
    assert!(
        repo.list(permit.account, 200, &Filter::default())
            .await?
            .is_empty()
    );
    cleanup(&pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn default_off_http_denies_without_database() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let pool =
        sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unreachable")?;
    let router = web::router(pool, Flags::default(), std::sync::Arc::new(Unpriced));
    for path in [
        "/en/account/hunts",
        "/en/account/hunts/compare?ids=bad",
        "/en/account/hunts/bad/share",
    ] {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
    }
    Ok(())
}

#[tokio::test]
async fn postgres_http_owner_details_comparison_and_bad_query()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;
    let Some((pool, schema)) = database().await? else {
        return Ok(());
    };
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105155256_t03_accounts.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105144852_t02_web_sessions.sql"
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105220221_t08_sessions.sql"
    ))
    .execute(&pool)
    .await?;
    let owner = Uuid::now_v7();
    let outsider = Uuid::now_v7();
    let flags = Flags {
        read: true,
        party: false,
    };
    let repo = store::Repository::new(pool.clone(), flags);
    let current = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    )?;
    let permit = Permit::from_verified_journal(owner, Uuid::now_v7(), 1, current)?;
    let mut a = fixture();
    a.started_at = current - 120;
    a.ended_at = current - 60;
    let mut b = a.clone();
    b.session_id = Uuid::now_v7();
    repo.project(&permit, &a, current + 60).await?;
    repo.project(&permit, &b, current + 60).await?;
    for (token, account) in [("a".repeat(64), owner), ("b".repeat(64), outsider)] {
        sqlx::query("INSERT INTO web_sessions (id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES ($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 hour')")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64)).execute(&pool).await?;
    }
    let router = web::router(pool.clone(), flags, std::sync::Arc::new(Prices));
    let cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, "a".repeat(64));
    let other_cookie = format!("{}={}", oteryn_web::session::COOKIE_NAME, "b".repeat(64));
    let response = router
        .clone()
        .oneshot(Request::get("/en/account/hunts").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    for path in [
        "/en/account/hunts?character=&place=&from=&until=&party=".to_owned(),
        format!("/en/account/hunts/{}", a.session_id),
        format!(
            "/pl/account/hunts/compare?ids={},{}",
            a.session_id, b.session_id
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        let html = String::from_utf8(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())?;
        assert!(html.contains("viewport"));
        assert!(html.contains("item:ruby"));
        assert!(!html.contains("<script"));
        assert!(
            html.contains("Hunt session analyzer") || html.contains("Analizator sesji polowania")
        );
    }
    for path in [
        format!("/en/account/hunts/{}", a.session_id),
        format!(
            "/en/account/hunts/compare?ids={},{}",
            a.session_id, b.session_id
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", &other_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    for path in [
        "/en/account/hunts?unknown=1",
        "/en/account/hunts?from=bad",
        "/en/account/hunts/compare?ids=bad",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let mut page_sessions = vec![a.session_id, b.session_id];
    for _ in 0..49 {
        let mut hunt = a.clone();
        hunt.session_id = Uuid::now_v7();
        repo.project(&permit, &hunt, current + 60).await?;
        page_sessions.push(hunt.session_id);
    }
    assert_hunt_pagination(&router, &"a".repeat(64), &page_sessions, 50).await?;

    let response = router
        .oneshot(
            Request::post(format!("/en/account/hunts/{}/share", a.session_id))
                .header("cookie", &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    cleanup(&pool, &schema).await?;
    Ok(())
}

async fn assert_hunt_pagination(
    browser: &axum::Router,
    token: &str,
    page_sessions: &[Uuid],
    page_size: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let get = async |query: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(browser
            .clone()
            .oneshot(
                Request::get(format!("/en/account/hunts{query}"))
                    .header(
                        "cookie",
                        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
                    )
                    .body(Body::empty())?,
            )
            .await?)
    };
    let first_page = get("?party=false").await?;
    assert_eq!(first_page.status(), StatusCode::OK);
    let html = async |body| -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(
            axum::body::to_bytes(body, 1024 * 1024).await?.to_vec(),
        )?)
    };
    let first_page: String = html(first_page.into_body()).await?;
    let next = first_page
        .split("rel=\"next\" href=\"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .ok_or("missing hunt continuation")?;
    let next = next.replace("&amp;", "&").replace("&#38;", "&");
    assert_eq!(next, format!("?offset={page_size}&party=false"));
    let second_page = get(&next).await?;
    assert_eq!(second_page.status(), StatusCode::OK);
    let second_page: String = html(second_page.into_body()).await?;
    assert_eq!(first_page.matches("class=\"op-card\"").count(), page_size);
    assert_eq!(second_page.matches("class=\"op-card\"").count(), 1);
    assert!(!second_page.contains("rel=\"next\""));
    for id in page_sessions {
        let href = format!("href=\"/en/account/hunts/{id}\"");
        assert_ne!(first_page.contains(&href), second_page.contains(&href));
    }
    assert_eq!(
        get("?offset=10001").await?.status(),
        StatusCode::BAD_REQUEST
    );

    Ok(())
}

#[test]
fn unclassified_place_preserves_measured_duration() {
    let mut session = fixture();
    session.places = [("".to_owned(), session.duration_seconds)].into();
    assert_eq!(session.validate(), Ok(()));
}

#[tokio::test]
async fn postgres_reconciled_solo_hunt_is_current_and_replay_safe()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::sessions;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use oteryn_internal_api::{
        guard::{Binding, Identity, IdentityMap, VerifiedClient},
        playerdata::sessions as codec,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await? else {
        eprintln!("PostgreSQL reconciled hunt test skipped: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let Some((pool, schema)) = isolated_database().await? else {
        return Err("missing test database".into());
    };
    oteryn_db::migrate(&pool).await?;

    let contract = include_str!(
        "../../../../docs/contracts/OTERYN_V2_GAME_JOURNAL_SESSIONS_CONTRACT_PROPOSAL.md"
    );
    let golden = |kind: &str| {
        contract
            .lines()
            .find(|line| line.starts_with('{') && line.contains(kind))
            .ok_or("missing G-9 example")
    };
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&pool)
            .await?;
    let start = now - 180;
    let segment = golden("\"record_kind\":\"HUNT_SEGMENT\"")?;
    let binding = codec::record(segment.as_bytes())?;
    let account = Uuid::parse_str(&binding.account)?;
    let character = Uuid::parse_str(&binding.character)?;
    let generation = Uuid::parse_str(&binding.generation)?;
    let session = Uuid::parse_str(&binding.session)?;
    let record = serde_json::from_str::<serde_json::Value>(segment)?;
    let world = record["record"]["world_id"]
        .as_str()
        .ok_or("missing world")?;
    let places = |range: std::ops::Range<usize>| {
        let start = range.start;
        let entries = range
            .map(|i| {
                let seconds = if i == start { 60 } else { 0 };
                format!(r#"{{"place_key":"place:cave{i:03}","duration_seconds":"{seconds}"}}"#)
            })
            .collect::<Vec<_>>();
        entries.join(",")
    };
    let original = r#"{"place_key":"place:cave","duration_seconds":"60"}"#;
    let first = segment
        .replace(original, &places(0..128))
        .replace("\"1793836800\"", &format!("\"{start}\""))
        .replace("\"1793836860\"", &format!("\"{}\"", start + 60))
        .replace("\"SESSION_END\"", "\"CONTEXT_CHANGE\"")
        .replace("\"final_segment\":true", "\"final_segment\":false");
    let final_segment = segment
        .replace(original, &places(128..257))
        .replace("\"1793836800\"", &format!("\"{}\"", start + 60))
        .replace("\"1793836860\"", &format!("\"{}\"", start + 120))
        .replace("\"source_revision\":\"1\"", "\"source_revision\":\"3\"")
        .replace("\"segment_index\":0", "\"segment_index\":1")
        .replace(&binding.segment, &Uuid::now_v7().to_string())
        .replace("\"rare_drop_count\":1", "\"rare_drop_count\":0");
    let drop = golden("\"record_kind\":\"RARE_DROP\"")?
        .replace("\"1793836830\"", &format!("\"{}\"", start + 30));

    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
         VALUES($1,'g9@example.test','x','active','en')",
    )
    .bind(account)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',
         source_authority='test',complete_through=$1,observed_at=$1 WHERE id=1",
    )
    .bind(now)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,
             projection_revision,source_observed_at,content_digest)
         VALUES($1,'test','1','1',$2,decode(repeat('00',32),'hex'))",
    )
    .bind(account)
    .bind(now)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_characters(account_id,character_id,world_id,name,availability)
         VALUES($1,$2,$3::uuid,'G9 Fixture','AVAILABLE')",
    )
    .bind(account)
    .bind(character)
    .bind(world)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_ownership_baselines(character_id,account_id,world_id,character_revision,
             from_projection_revision,to_projection_revision,projection_epoch,recovery_generation,accepted_at)
         VALUES($1,$2,$3::uuid,1,1,1,1,1,to_timestamp($4))",
    )
    .bind(character)
    .bind(account)
    .bind(world)
    .bind(start - 1)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_g9_streams(source_authority,account_id,stream_generation,admitted)
         VALUES($1,$2,$3,true)",
    )
    .bind(&binding.authority)
    .bind(account)
    .bind(generation)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO pd_g9_catalogue_keys
         SELECT $1,'fixture.v1',unnest(ARRAY['vocation:knight','place:cave','item:ruby','rarity:rare'])",
    )
    .bind(&binding.authority)
    .execute(&pool)
    .await?;

    sqlx::query("INSERT INTO pd_g9_catalogue_keys SELECT $1,'fixture.v1','place:cave' || lpad(n::text,3,'0') FROM generate_series(0,256) n")
        .bind(&binding.authority).execute(&pool).await?;

    let identity = Identity::san("sessions.oteryn.internal")?;
    let identities = IdentityMap::new(vec![Binding {
        identity: identity.clone(),
        group: sessions::GROUP.into(),
    }])?;
    let app = sessions::router(
        pool.clone(),
        sessions::Settings {
            ingest: true,
            source: binding.authority.clone(),
            ..sessions::Settings::default()
        },
        Arc::new(identities),
    );
    let publish = async |bytes: &str| -> Result<StatusCode, Box<dyn std::error::Error>> {
        let mut request = Request::post(sessions::RECORDS)
            .header("content-type", "application/json")
            .body(Body::from(bytes.to_owned()))?;
        request
            .extensions_mut()
            .insert(VerifiedClient::from_verified_tls13_http11(identity.clone()));
        Ok(app.clone().oneshot(request).await?.status())
    };
    let reader = projection::Reader::new(
        pool.clone(),
        &binding.authority,
        Flags {
            read: true,
            party: false,
        },
    );
    let disabled = projection::Reader::new(pool.clone(), &binding.authority, Flags::default());
    let filter = Filter::default();
    assert!(matches!(
        disabled.read(account, now, &filter, &[]).await,
        Err(Error::Unavailable)
    ));
    let too_many: [Uuid; 9] = std::array::from_fn(|_| Uuid::now_v7());
    for ids in [too_many.as_slice(), &[session, session]] {
        assert!(matches!(
            reader.read(account, now, &filter, ids).await,
            Err(Error::Invalid)
        ));
    }

    // A final segment can arrive first. Neither it nor the prefix missing the
    // sealed drop may produce a hunt, including through an explicit detail read.
    for bytes in [&final_segment, &first] {
        assert_eq!(publish(bytes).await?, StatusCode::OK);
        assert!(reader.read(account, now, &filter, &[]).await?.is_empty());
        assert!(matches!(
            reader.read(account, now, &filter, &[session]).await,
            Err(Error::NotFound)
        ));
    }
    assert_eq!(publish(&drop).await?, StatusCode::OK);
    let result = reader.read(account, now, &filter, &[]).await?;
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].session.session_id, session);
    assert_eq!(result[0].session.character_id, character);
    assert_eq!(result[0].session.duration_seconds, 120);
    assert_eq!(result[0].session.places.len(), 257);
    assert_eq!(result[0].session.experience_gained, 200);
    assert_eq!(result[0].session.party, None);
    assert_eq!(result[0].drops.len(), 1);
    assert_eq!(result[0].drops[0].item_key, "item:ruby");
    assert_eq!(result[0].drops[0].occurred_at, start + 30);
    assert_eq!(result[0].session.loot.get("item:ruby"), Some(&2));
    for bytes in [&first, &final_segment, &drop] {
        assert_eq!(publish(bytes).await?, StatusCode::OK);
    }
    assert_eq!(
        reader.read(account, now, &filter, &[session]).await?,
        result
    );
    assert!(matches!(
        reader.read(Uuid::now_v7(), now, &filter, &[session]).await,
        Err(Error::Unavailable | Error::NotFound)
    ));

    // The configured G-9 browser uses a 20-row boundary. Open its rendered
    // continuation and check that none of the 21 eligible sessions disappear.
    let mut page_sessions = vec![session];
    for revision in 4..=23 {
        let id = Uuid::now_v7();
        let bytes = segment
            .replace(&binding.session, &id.to_string())
            .replace(&binding.segment, &Uuid::now_v7().to_string())
            .replace("\"1793836800\"", &format!("\"{start}\""))
            .replace("\"1793836860\"", &format!("\"{}\"", start + 60))
            .replace(
                "\"source_revision\":\"1\"",
                &format!("\"source_revision\":\"{revision}\""),
            )
            .replace("\"rare_drop_count\":1", "\"rare_drop_count\":0");
        assert_eq!(publish(&bytes).await?, StatusCode::OK);
        page_sessions.push(id);
    }
    let token = "a".repeat(64);
    use sha2::{Digest, Sha256};
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES ($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 hour')")
        .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64))
        .execute(&pool).await?;
    let browser = web::configured_router_from(
        pool.clone(),
        |key| match key {
            "OTERYN_PLAYERDATA_HUNTS_READ" => Some("true".into()),
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY" => Some(binding.authority.clone()),
            _ => None,
        },
        crate::sessions::party_privacy_accepted(),
    );
    assert_hunt_pagination(&browser, &token, &page_sessions, 20).await?;

    let transfer = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_commands(id,issuer_decision_id,request_key,command,account_id,
             target_account_id,binding_json,intent_json)
         VALUES($1,$1,$1::uuid::text,'TransferCharacterOwnership',$2,$3,
                json_build_object('character_id',$4::uuid::text)::text,'{}')",
    )
    .bind(transfer)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(character)
    .execute(&pool)
    .await?;
    assert!(reader.read(account, now, &filter, &[]).await?.is_empty());
    assert_eq!(publish(&first).await?, StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("DELETE FROM character_commands WHERE id=$1")
        .bind(transfer)
        .execute(&pool)
        .await?;

    assert_eq!(
        reader.read(account, now, &filter, &[session]).await?,
        result
    );

    // Each member expires independently. Expiry of the earliest segment must
    // hide the entire hunt even while its final segment remains live.
    let expired_at = start + 60 + 90 * 86400;
    assert!(
        reader
            .read(account, expired_at, &filter, &[])
            .await?
            .is_empty()
    );
    assert_eq!(publish(&first).await?, StatusCode::OK);
    assert!(
        reader
            .read(account, expired_at, &filter, &[])
            .await?
            .is_empty()
    );

    // Grow the same data set to 50 hunts and verify the production journal
    // router advances by the same size used by its query.
    for revision in 24..=52 {
        let hunt = segment
            .replace(
                "\"source_revision\":\"1\"",
                &format!("\"source_revision\":\"{revision}\""),
            )
            .replace(&binding.session, &Uuid::now_v7().to_string())
            .replace(&binding.segment, &Uuid::now_v7().to_string())
            .replace("\"1793836800\"", &format!("\"{}\"", start + revision))
            .replace("\"1793836860\"", &format!("\"{}\"", start + revision + 60))
            .replace("\"rare_drop_count\":1", "\"rare_drop_count\":0");
        assert_eq!(publish(&hunt).await?, StatusCode::OK, "hunt {revision}");
    }
    let browser = web::mount(
        journal::Journal {
            pool: pool.clone(),
            source: binding.authority.clone(),
        },
        None,
        Flags {
            read: true,
            party: false,
        },
        Arc::new(Unpriced),
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut offset = 0;
    for expected in [20, 20, 10] {
        let response = browser
            .clone()
            .oneshot(
                Request::get(format!("/en/account/hunts?offset={offset}"))
                    .header("cookie", format!("__Host-oteryn_session={token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await?
                .to_vec(),
        )?;
        let step: usize = html
            .split_once("max=\"10000\" step=\"")
            .ok_or("missing offset step")?
            .1
            .split_once('"')
            .ok_or("invalid offset step")?
            .0
            .parse()?;
        let links = html.split("<h2><a href=\"/en/account/hunts/").skip(1);
        let before = seen.len();
        for link in links {
            assert!(
                seen.insert(
                    link.split_once('"')
                        .ok_or("invalid hunt link")?
                        .0
                        .to_owned()
                )
            );
        }
        assert_eq!(seen.len() - before, expected);
        offset += step;
    }
    assert_eq!(seen.len(), 50);
    assert!(seen.contains(&session.to_string()));

    let restore = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO character_restore_notices(restore_event_id,notice_json,new_recovery_generation)
         VALUES($1,'{}','00000000000000000002')",
    )
    .bind(restore)
    .execute(&pool)
    .await?;
    assert!(matches!(
        reader.read(account, now, &filter, &[session]).await,
        Err(Error::Unavailable)
    ));
    sqlx::query(
        "UPDATE character_restore_notices SET acknowledged_at=now() WHERE restore_event_id=$1",
    )
    .bind(restore)
    .execute(&pool)
    .await?;
    // Ingest may acknowledge retained exact bytes in the old generation.
    assert_eq!(publish(&first).await?, StatusCode::OK);
    assert!(matches!(
        reader.read(account, now, &filter, &[session]).await,
        Err(Error::Unavailable)
    ));
    cleanup(&pool, &schema).await?;
    Ok(())
}
