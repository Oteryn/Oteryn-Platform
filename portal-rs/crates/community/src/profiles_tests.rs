use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
#[tokio::test]
async fn profile_localized_presence_and_vocation() -> TestResult {
    for (en, expected, online) in [(true, "No vocation", "Yes"), (false, "Bez profesji", "Tak")] {
        let c = Character {
            name: "Aldric".into(),
            world: Some("North".into()),
            online: Some(true),
            vocation: 6,
            skills_link: true,
            ..Default::default()
        };
        let response = page(en, StatusCode::OK, "", Some(c));
        let html = String::from_utf8(to_bytes(response.into_body(), 20000).await?.to_vec())?;
        assert!(html.contains(expected) && html.contains("North"));
        assert!(html.contains(&format!("<dd>{online}</dd>")));
        assert!(html.contains("/characters/Aldric/skills"));
    }
    Ok(())
}

struct Visible(bool);
impl Privacy for Visible {
    fn visible<'a>(&'a self, _: &'a str) -> DecisionFuture<'a> {
        Box::pin(async { Ok(self.0) })
    }
}
struct DetailedPrivacy;
impl crate::families::SkillsPrivacy for DetailedPrivacy {
    fn allows_skills<'a>(
        &'a self,
        character: &'a str,
        epoch: &'a str,
    ) -> crate::families::PrivacyFuture<'a> {
        Box::pin(
            async move { Ok(epoch == "1" && character == "01934f10-7c04-7001-805b-3b1122334401") },
        )
    }
}
impl Privacy for DetailedPrivacy {
    fn visible<'a>(&'a self, _: &'a str) -> DecisionFuture<'a> {
        Box::pin(async { Ok(true) })
    }
    fn fields<'a>(
        &'a self,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<details::Visibility, Unavailable>> + Send + 'a>> {
        Box::pin(async {
            Ok(details::Visibility {
                status: true,
                guild: true,
                house: true,
                skills: true,
                deaths: true,
                comment: Some("<script>private text</script>".into()),
            })
        })
    }
}
struct DetailsFixture;
impl details::PublicDetails for DetailsFixture {
    fn current<'a>(&'a self, subject: &'a details::Subject) -> details::DetailsFuture<'a> {
        Box::pin(async move {
            assert_eq!(subject.epoch, "1");
            Ok(details::Details {
                guild: Some(("Fixture Guild".into(), "Leader".into())),
                house: Some("Fixture House".into()),
                skills: Some([12, 10, 10, 10, 10, 90, 50, 10]),
                deaths: Some(vec![details::Death {
                    occurred_at: time::OffsetDateTime::now_utc().unix_timestamp() - 60,
                    level: 400,
                }]),
            })
        })
    }
}
struct FenceDuringRead(PgPool);
impl details::PublicDetails for FenceDuringRead {
    fn current<'a>(&'a self, _: &'a details::Subject) -> details::DetailsFuture<'a> {
        Box::pin(async move {
            sqlx::query("UPDATE public_projection_state SET highest_epoch=2")
                .execute(&self.0)
                .await
                .map_err(|_| Unavailable)?;
            Ok(details::Details::default())
        })
    }
}
async fn send(app: Router, path: &str) -> Result<Response, Box<dyn std::error::Error>> {
    Ok(app
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?)
}
#[tokio::test]
async fn search_success_refusal_bad_input() -> TestResult {
    let db = PgPool::connect_lazy("postgres://portal@127.0.0.1:1/unreachable")?;
    let app = router(db.clone(), true, Arc::new(FailClosed));
    let r = send(app.clone(), "/en/characters?name=%20Aldric%20").await?;
    assert_eq!(r.status(), StatusCode::FOUND);
    assert_eq!(r.headers()[header::LOCATION], "/en/characters/Aldric");
    for path in [
        "/en/characters?name=a&name=b",
        "/en/characters?name=%FF",
        "/en/characters?name=Hero%",
        "/en/characters?name=Hero%2G",
        "/en/characters?name=..",
        "/en/characters?name=a%2Fb",
        "/en/characters?name=",
        "/en/characters/Aldric?extra=1",
    ] {
        assert_eq!(
            send(app.clone(), path).await?.status(),
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
    assert_eq!(
        send(router(db, false, Arc::new(FailClosed)), "/en/characters")
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            app.clone(),
            &format!("/en/characters?name={}", "x".repeat(65))
        )
        .await?
        .status(),
        StatusCode::BAD_REQUEST
    );
    for lang in ["pl", "en"] {
        let r = send(app.clone(), &format!("/{lang}/characters")).await?;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store, private");
        let b = String::from_utf8(to_bytes(r.into_body(), 20000).await?.to_vec())?;
        assert!(b.contains("label for=\"name\""));
    }
    Ok(())
}
#[tokio::test]
async fn postgres_profile_success_privacy_fences_and_name_handoff() -> TestResult {
    let started = std::time::Instant::now();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping profile PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("profiles_{}", uuid::Uuid::now_v7().simple());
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
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261105180000_t24_public_snapshots.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261115120019_fix_a2-l8_projection_conflicts.sql"
    ))
    .execute(&db)
    .await?;
    sqlx::raw_sql("CREATE TABLE community_privacy_revision(id integer PRIMARY KEY,revision bigint NOT NULL DEFAULT 0); INSERT INTO community_privacy_revision(id) VALUES(1)").execute(&db).await?;
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1")
        .execute(&db)
        .await?;
    let payload = serde_json::json!({"profile":[{"world_id":"world-fixture","name":"Aldric","level":"412","vocation":4,"guild_visible":true,"guild":[{"guild_id":"guild-fixture","rank_level":1}]}]});
    sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) VALUES ('character_profile','subject-fixture',1,1,extract(epoch FROM now())::bigint,$1)").bind(payload).execute(&db).await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload) VALUES ('character_profile','',true,1,1,extract(epoch FROM now())::bigint,'{}')").execute(&db).await?;
    sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) SELECT family,'other-world',epoch,version,watermark,jsonb_set(jsonb_set(payload,'{profile,0,world_id}','\"second-world\"'),'{profile,0,name}','\"Other Hero\"') FROM public_snapshots WHERE subject='subject-fixture'").execute(&db).await?;
    let app = router(db.clone(), true, Arc::new(Visible(true)));
    assert_eq!(
        send(
            router(db.clone(), true, Arc::new(FailClosed)),
            "/en/characters/Unknown"
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    for name in ["Élodie", "100% Hero", "Name?Tag#One"] {
        sqlx::query("UPDATE public_snapshots SET payload=jsonb_set(payload,'{profile,0,name}',to_jsonb($1::text)) WHERE subject='other-world'").bind(name).execute(&db).await?;
        let encoded =
            percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC);
        assert_eq!(
            send(app.clone(), &format!("/en/characters/{encoded}"))
                .await?
                .status(),
            StatusCode::OK,
            "{name}"
        );
    }
    let r = send(app.clone(), "/en/characters/aldric").await?;
    assert_eq!(r.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(r.into_body(), 20000).await?.to_vec())?;
    assert!(body.contains("412"));
    assert!(body.contains("Paladin") && body.contains("World</dt><dd>Unavailable"));
    assert!(body.contains("Online now</dt><dd>Unavailable"));
    assert!(!body.contains("subject-fixture") && !body.contains("world-fixture"));
    let public_id = uuid::Uuid::now_v7();
    sqlx::query(
        "UPDATE public_snapshots
         SET subject=$1,payload=jsonb_set(payload,'{profile,0,name}',to_jsonb('Élodie  Hero'::text))
         WHERE subject='other-world'",
    )
    .bind(public_id.to_string())
    .execute(&db)
    .await?;
    let directory = |privacy: Arc<dyn Privacy>| Directory {
        db: db.clone(),
        privacy,
        details: DetailSource::Stored(details::Config::default()),
    };
    let provider = search_provider(directory(Arc::new(Visible(true))));
    let hits = provider("en".into(), "Élodie  Hero".into(), 1)
        .await
        .map_err(|status| status.to_string())?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].href, "/en/characters/%C3%89lodie%20%20Hero");
    assert_eq!(hits[0].title, "Élodie  Hero");
    let identity = directory(Arc::new(Visible(true)))
        .identity_by_id(public_id)
        .await
        .map_err(|_| "profile unavailable")?
        .ok_or("profile not found")?;
    assert_eq!(identity.name, hits[0].title);

    let hidden = search_provider(directory(Arc::new(Visible(false))));
    assert!(
        hidden("en".into(), "Élodie  Hero".into(), 1)
            .await
            .map_err(|status| status.to_string())?
            .is_empty()
    );
    assert!(matches!(
        provider("pl".into(), "x".repeat(65), 1).await,
        Err(StatusCode::UNPROCESSABLE_ENTITY)
    ));
    assert!(matches!(
        provider("pl".into(), "Aldric".into(), 1001).await,
        Err(StatusCode::UNPROCESSABLE_ENTITY)
    ));

    let detailed = send(
        router_with_details(
            db.clone(),
            true,
            Arc::new(DetailedPrivacy),
            Arc::new(DetailsFixture),
        ),
        "/en/characters/Aldric",
    )
    .await?;
    assert_eq!(detailed.status(), StatusCode::OK);
    let details_body = String::from_utf8(to_bytes(detailed.into_body(), 20000).await?.to_vec())?;
    assert!(
        details_body.contains("Fixture Guild")
            && details_body.contains("Fixture House")
            && details_body.contains("Death (time and level)")
    );
    assert!(!details_body.contains("<script>"));
    assert!(details_body.contains("private text"));
    assert!(!body.contains("Fixture Guild"));
    let missing_details = send(
        router(db.clone(), true, Arc::new(DetailedPrivacy)),
        "/en/characters/Aldric",
    )
    .await?;
    let missing_body =
        String::from_utf8(to_bytes(missing_details.into_body(), 20000).await?.to_vec())?;
    assert!(missing_body.contains("Guild and rank</dt><dd>Unavailable"));
    assert!(missing_body.contains("Skills</dt><dd>Unavailable"));
    let denied_fields = send(
        router_with_details(
            db.clone(),
            true,
            Arc::new(Visible(true)),
            Arc::new(DetailsFixture),
        ),
        "/en/characters/Aldric",
    )
    .await?;
    let denied_body =
        String::from_utf8(to_bytes(denied_fields.into_body(), 20000).await?.to_vec())?;
    assert!(!denied_body.contains("Fixture Guild") && !denied_body.contains("Fixture House"));
    assert!(!denied_body.contains("private text"));
    assert_eq!(
        send(
            router(db.clone(), true, Arc::new(Visible(false))),
            "/en/characters/Aldric"
        )
        .await?
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            router(db.clone(), true, Arc::new(FailClosed)),
            "/en/characters/Aldric"
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(app.clone(), "/en/characters/Unknown").await?.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query("INSERT INTO public_snapshots SELECT family,'second-fixture',false,epoch,version,watermark,payload,NULL FROM public_snapshots WHERE subject='subject-fixture'").execute(&db).await?;
    assert_eq!(
        send(app.clone(), "/en/characters/Aldric").await?.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query("DELETE FROM public_snapshots WHERE subject='second-fixture'")
        .execute(&db)
        .await?;
    let fenced = router_with_details(
        db.clone(),
        true,
        Arc::new(Visible(true)),
        Arc::new(FenceDuringRead(db.clone())),
    );
    assert_eq!(
        send(fenced, "/en/characters/Aldric").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1")
        .execute(&db)
        .await?;
    sqlx::query("UPDATE public_snapshots SET watermark=watermark-31 WHERE is_watermark")
        .execute(&db)
        .await?;
    assert_eq!(
        send(app.clone(), "/en/characters/Aldric").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(matches!(
        provider("en".into(), "Élodie  Hero".into(), 1).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    sqlx::query("UPDATE public_projection_state SET highest_epoch=2")
        .execute(&db)
        .await?;
    assert_eq!(
        send(app, "/en/characters/Aldric").await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    eprintln!(
        "postgres_profile_success_privacy_fences_and_name_handoff {:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn w3_c06_009_projection_names_match_route_validation() {
    for name in ["Élodie", "100% Hero", "Name?Tag#One", "..."] {
        assert!(crate::ingest::valid_projection_name(name));
        assert!(valid_name(name), "{name}");
    }
    for name in [".", "..", "A/B", "A\\B", "A\"B", "A\u{200b}B", "A\nB"] {
        assert!(!valid_name(name), "{name}");
    }
}

#[tokio::test]
async fn postgres_profile_joins_only_current_public_details() -> TestResult {
    let database = crate::audit06_test_db::Database::new().await?;
    let db = &database.db;
    let character = "01934f10-7c04-7001-805b-3b1122334401";
    let world = "01934f10-7c02-7001-805b-3b1122334401";
    let guild = "01934f10-7c06-7001-805b-3b1122334401";
    let authority = "oteryn:game:primary";
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let profile = serde_json::json!({"profile":[{
        "world_id":world,"name":"Aldric","level":"412","vocation":4,
        "guild_visible":true,"guild":[{"guild_id":guild,"rank_level":1}]
    }]});
    let guild_payload = serde_json::json!({
        "contract_version":2,"source_authority":authority,"guild_id":guild,
        "guild":[{"world_id":world,"name":"Red Rose","state":"ACTIVE",
        "founded_at":(now-3600).to_string(),"ranks":[{"level":1,"name":"Leader"},
        {"level":2,"name":"Vice Leader"},{"level":3,"name":"Member"}],
        "members":[{"character_id":character,"name":"Earlier Name",
        "rank_level":1,"joined_at":(now-60).to_string()}]}]
    });
    let skills = serde_json::json!([{"world_id":world,"character_revision":"19",
        "level":"412","total_experience":"11400000000","magic_level":12,"fist_level":10,
        "club_level":10,"sword_level":10,"axe_level":10,"distance_level":90,
        "shielding_level":50,"fishing_level":10}]);
    let deaths = serde_json::json!([{
        "death_occurrence_id":"01934f10-7c08-7001-805b-3b1122334401",
        "occurred_at":(now-60).to_string(),"level":"413","pvp":false,
        "killers":[{"kind":"creature","creature_key":"oteryn:monster.dragon","name":"Dragon"}]
    }]);
    sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
         VALUES ('character_profile',$1,false,1,1,$2,$3),
                ('character_profile','',true,1,1,$2,'null'),
                ('guild',$4,false,1,1,$2,$5),
                ('guild','v2',true,1,1,$2,jsonb_build_object('contract_version',2,'source_authority',$6::text))",
    )
    .bind(character).bind(now).bind(&profile).bind(guild).bind(&guild_payload).bind(authority)
    .execute(db).await?;
    sqlx::query(
        "INSERT INTO public_character_families_v2(family,character_id,source_authority,epoch,revision,observed,body)
         VALUES ('character_skills',$1::text::uuid,$2,1,1,$3,$4)",
    )
    .bind(character).bind(authority).bind(now).bind(&skills).execute(db).await?;
    sqlx::query(
        "INSERT INTO public_character_families_v2_watermarks(family,source_authority,epoch,complete_through)
         VALUES ('character_skills',$1,1,$2)",
    )
    .bind(authority).bind(now).execute(db).await?;
    sqlx::query(
        "INSERT INTO public_deaths_v2(subject,authority,epoch,revision,observed,digest,deaths)
         VALUES ($1,$2,1,1,$3,decode('00','hex'),$4)",
    )
    .bind(character)
    .bind(authority)
    .bind(now)
    .bind(&deaths)
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO public_deaths_v2_watermark(id,authority,epoch,complete_through)
         VALUES (1,$1,1,$2)",
    )
    .bind(authority)
    .bind(now)
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO public_houses_v2(subject,source_authority,epoch,revision,observed,payload)
         VALUES ($1 || ':rose-house',$2,1,1,$3,$4)",
    )
    .bind(world)
    .bind(authority)
    .bind(now)
    .bind(
        serde_json::json!({"world_id":world,"house_key":"rose-house","house":[{
            "name":"Rose House","kind":"private_house","town":"example","size_sqm":"24",
            "beds":"1","rent_gold":"5000","status":"OWNED","owner_kind":"CHARACTER",
            "owner_name":"Aldric","paid_until":(now+3600).to_string()
        }]}),
    )
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT INTO public_houses_v2_watermark(id,source_authority,epoch,complete_through)
         VALUES (1,$1,1,$2)",
    )
    .bind(authority)
    .bind(now)
    .execute(db)
    .await?;

    let configuration = |key: &str| match key {
        "OTERYN_ENV" | "APP_ENV" => Some("testing".into()),
        "PORTAL_PUBLIC_PROJECTIONS_AUTHORITY" => Some(authority.into()),
        "PORTAL_ONLINE_ENABLED"
        | "PORTAL_PUBLIC_PROJECTIONS_ENABLED"
        | "PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED"
        | "PORTAL_GUILDS_ENABLED"
        | "PORTAL_G4_SKILLS_SERVING_ENABLED"
        | "PORTAL_DEATHS_ENABLED" => Some("true".into()),
        _ => None,
    };
    let directory = |config, privacy: Arc<dyn Privacy>| Directory {
        db: db.clone(),
        privacy,
        details: DetailSource::Stored(config),
    };
    let config = details::Config::from_env(configuration);
    let app = directory(config.clone(), Arc::new(DetailedPrivacy))
        .router(true)
        .merge(crate::families::router(
            db.clone(),
            Arc::new(DetailedPrivacy),
            crate::families::ServingConfig {
                skills: true,
                source_authority: authority.into(),
                ..Default::default()
            },
            oteryn_web::session::SessionLayer::new(db.clone()),
        ));
    sqlx::query("INSERT INTO world_status(id,name) VALUES ($1::uuid,'Northern Isles')")
        .bind(world)
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO public_snapshots(family,subject,is_watermark,epoch,version,watermark,payload)
         VALUES ('world_online',$1,false,1,1,$2,$3),('world_online','',true,1,1,$2,'null')",
    )
    .bind(world)
    .bind(now)
    .bind(serde_json::json!({"characters":[{"name":"Aldric","level":"412","vocation":4}]}))
    .execute(db)
    .await?;
    let pl = send(app.clone(), "/pl/characters/Aldric").await?;
    let html = String::from_utf8(to_bytes(pl.into_body(), 20000).await?.to_vec())?;
    for value in [
        "Northern Isles",
        "Paladyn",
        "Teraz w grze</dt><dd>Tak",
        "/pl/characters/Aldric/skills",
    ] {
        assert!(html.contains(value), "{value}");
    }
    let href = html
        .split("href=\"")
        .filter_map(|s| s.split_once('"'))
        .map(|(link, _)| link)
        .find(|link| link.ends_with("/skills"))
        .ok_or("missing skills link")?;
    assert_eq!(send(app.clone(), href).await?.status(), StatusCode::OK);
    let hidden_status =
        profile_html(directory(config.clone(), Arc::new(Visible(true))).router(true)).await?;
    assert!(hidden_status.contains("Online now</dt><dd>Unavailable"));
    sqlx::query("UPDATE public_snapshots SET watermark=watermark-31 WHERE family='world_online' AND is_watermark").execute(db).await?;
    let guild_detail = "Red Rose · Leader";
    let skill_detail = "Distance fighting</dt><dd>90";
    let death_detail = " · 413";
    let body = profile_html(app.clone()).await?;
    assert!(body.contains("Online now</dt><dd>Unavailable"));
    assert!(body.contains("/en/characters/Aldric/skills"));
    for detail in [guild_detail, skill_detail, death_detail] {
        assert!(body.contains(detail), "missing eligible detail {detail}");
    }
    for hidden in [
        "Rose House",
        "House</dt>",
        "Dragon",
        world,
        guild,
        character,
    ] {
        assert!(!body.contains(hidden), "disclosed {hidden}");
    }

    for (disabled, absent) in [
        ("PORTAL_PUBLIC_PROFILE_DETAILS_ENABLED", None),
        ("PORTAL_GUILDS_ENABLED", Some(guild_detail)),
        ("PORTAL_G4_SKILLS_SERVING_ENABLED", Some(skill_detail)),
        ("PORTAL_DEATHS_ENABLED", Some(death_detail)),
    ] {
        let config = details::Config::from_env(|key| {
            if key == disabled {
                None
            } else {
                configuration(key)
            }
        });
        let body = profile_html(directory(config, Arc::new(DetailedPrivacy)).router(true)).await?;
        assert_eq!(
            body.contains("/skills"),
            disabled != "PORTAL_G4_SKILLS_SERVING_ENABLED"
        );
        for detail in [guild_detail, skill_detail, death_detail] {
            assert_eq!(
                body.contains(detail),
                absent.is_some_and(|absent| absent != detail),
                "{disabled}: {detail}"
            );
        }
    }
    let private_fields =
        profile_html(directory(config.clone(), Arc::new(Visible(true))).router(true)).await?;
    assert!(!private_fields.contains("/skills"));
    for detail in [guild_detail, skill_detail, death_detail] {
        assert!(!private_fields.contains(detail));
    }
    let hidden = send(
        directory(config, Arc::new(Visible(false))).router(true),
        "/en/characters/Aldric",
    )
    .await?;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);

    let cases = [
        (
            "UPDATE public_snapshots SET watermark=watermark-31 WHERE family='guild' AND is_watermark",
            guild_detail,
        ),
        (
            "UPDATE public_snapshots SET payload=jsonb_set(payload,'{guild,0,members,0,rank_level}','2') WHERE family='guild' AND NOT is_watermark",
            guild_detail,
        ),
        (
            "UPDATE public_snapshots SET payload=jsonb_set(payload,'{guild}','[]') WHERE family='guild' AND NOT is_watermark",
            guild_detail,
        ),
        (
            "UPDATE public_snapshots SET payload=jsonb_set(payload,'{guild,0,world_id}','\"01934f10-7c02-7001-805b-3b1122334402\"') WHERE family='guild' AND NOT is_watermark",
            guild_detail,
        ),
        (
            "UPDATE public_character_families_v2 SET body=jsonb_set(body,'{0,world_id}','\"01934f10-7c02-7001-805b-3b1122334402\"')",
            skill_detail,
        ),
        (
            "UPDATE public_character_families_v2 SET epoch=2",
            skill_detail,
        ),
        (
            "UPDATE public_character_families_v2 SET source_authority='unrelated'",
            skill_detail,
        ),
        (
            "UPDATE public_character_families_v2 SET body='[]'",
            skill_detail,
        ),
        (
            "UPDATE public_deaths_v2 SET observed=observed+1",
            death_detail,
        ),
        ("UPDATE public_deaths_v2 SET observed=NULL", death_detail),
        ("UPDATE public_deaths_v2 SET epoch=2", death_detail),
        (
            "UPDATE public_deaths_v2 SET subject='01934f10-7c04-7001-805b-3b1122334402'",
            death_detail,
        ),
        (
            "UPDATE public_deaths_v2_watermark SET complete_through=complete_through-31",
            death_detail,
        ),
        (
            "UPDATE public_snapshots SET previous_snapshot=CASE WHEN NOT is_watermark THEN jsonb_build_object('epoch','1','payload',jsonb_set(payload,'{profile,0,world_id}','\"01934f10-7c02-7001-805b-3b1122334402\"')) END,watermark=watermark+1 WHERE family='character_profile'",
            death_detail,
        ),
        ("UPDATE public_deaths_v2 SET deaths='[]'", death_detail),
    ];
    for (change, absent) in cases {
        sqlx::query(sqlx::AssertSqlSafe(change)).execute(db).await?;
        let body = profile_html(app.clone()).await?;
        assert_eq!(body.contains("/skills"), absent != skill_detail);
        for detail in [guild_detail, skill_detail, death_detail] {
            assert_eq!(
                body.contains(detail),
                detail != absent,
                "{change}: {detail}"
            );
        }
        sqlx::query("UPDATE public_snapshots SET watermark=$1,payload=CASE WHEN is_watermark THEN payload ELSE $2 END WHERE family='guild'")
            .bind(now).bind(&guild_payload).execute(db).await?;
        sqlx::query("UPDATE public_character_families_v2 SET epoch=1,source_authority=$1,body=$2")
            .bind(authority)
            .bind(&skills)
            .execute(db)
            .await?;
        sqlx::query("UPDATE public_deaths_v2 SET observed=$1,deaths=$2,subject=$3,epoch=1")
            .bind(now)
            .bind(&deaths)
            .bind(character)
            .execute(db)
            .await?;
        sqlx::query("UPDATE public_deaths_v2_watermark SET complete_through=$1")
            .bind(now)
            .execute(db)
            .await?;
        sqlx::query("UPDATE public_snapshots SET watermark=$1,previous_snapshot=NULL WHERE family='character_profile'")
            .bind(now).execute(db).await?;
    }
    for (family, subject, absent) in [
        ("guild", guild, guild_detail),
        ("character_skills", character, skill_detail),
        ("character_deaths", character, death_detail),
    ] {
        sqlx::query("INSERT INTO public_projection_conflicts(family,subject,epoch,revision) VALUES ($1,$2,1,1)")
            .bind(family).bind(subject).execute(db).await?;
        let body = profile_html(app.clone()).await?;
        for detail in [guild_detail, skill_detail, death_detail] {
            assert_eq!(
                body.contains(detail),
                detail != absent,
                "{family}: {detail}"
            );
        }
        sqlx::query("DELETE FROM public_projection_conflicts WHERE family=$1")
            .bind(family)
            .execute(db)
            .await?;
    }
    database.close().await
}

async fn profile_html(app: Router) -> Result<String, Box<dyn std::error::Error>> {
    let response = send(app, "/en/characters/Aldric").await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 20000).await?.to_vec(),
    )?)
}
