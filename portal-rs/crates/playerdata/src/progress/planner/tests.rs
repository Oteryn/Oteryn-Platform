use super::*;
use sqlx::postgres::PgPoolOptions;

fn goal(date: &str) -> NewGoal {
    NewGoal {
        request_id: Uuid::now_v7(),
        kind: "quest".into(),
        title: " Gnomish mission ".into(),
        remind_on: date.into(),
    }
}

#[test]
fn validates_goal_kind_title_and_calendar_date() -> Result<(), Box<dyn std::error::Error>> {
    let today = Date::from_calendar_date(2026, time::Month::November, 25)?;
    let validate = |input: &NewGoal| {
        let (_, date) = input.fields()?;
        validate_reminder(date, today)
    };
    let today_goal = goal("2026-11-25");
    assert_eq!(today_goal.fields()?, ("Gnomish mission", Some(today)));
    validate(&today_goal)?;
    for date in ["2026-11-24", "2026-11-31", "2026-1-01", "2027-11-26"] {
        assert!(matches!(validate(&goal(date)), Err(Error::Invalid)));
    }
    let mut input = goal("");
    input.title = "a".repeat(121);
    assert!(matches!(validate(&input), Err(Error::Invalid)));
    input.title = "a\nb".into();
    assert!(matches!(validate(&input), Err(Error::Invalid)));
    input.title = "Gnomish mission".into();
    input.kind = "unknown".into();
    assert!(matches!(validate(&input), Err(Error::Invalid)));
    Ok(())
}

#[tokio::test]
async fn owner_gets_one_due_reminder_and_can_complete_it() -> Result<(), Box<dyn std::error::Error>>
{
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let admin = PgPool::connect(&url).await?;
    let schema = format!("gap47_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let options = (*admin.connect_options())
        .clone()
        .options([("search_path", &schema)]);
    let pool = PgPoolOptions::new().connect_with(options).await?;
    let result = async {
        sqlx::query("CREATE TABLE accounts (id uuid PRIMARY KEY, status text, email_verified_at timestamptz, native_security_generation bigint DEFAULT 1)").execute(&pool).await?;
        sqlx::raw_sql(include_str!("../../../../../migrations/20261125100026_gap47_journal_goals.sql"))
            .execute(&pool).await?;
        sqlx::raw_sql(include_str!("../../../../../migrations/20261202160010_playerdata_goal_requests.sql"))
            .execute(&pool).await?;
        let owner = Uuid::now_v7();
        let other = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,status,email_verified_at) VALUES ($1,'active',now()),($2,'active',now())")
            .bind(owner).bind(other).execute(&pool).await?;
        let today: Date = sqlx::query_scalar("SELECT (now() AT TIME ZONE 'UTC')::date").fetch_one(&pool).await?;
        let first = goal(&today.to_string());
        let id = first.request_id;
        let mut retry = goal(&today.to_string());
        retry.request_id = id;
        create(&pool, owner, first, None).await?;
        create(&pool, owner, retry, None).await?;
        let yesterday = (today - Duration::days(1)).to_string();
        sqlx::query("UPDATE pd_journal_goals SET remind_on=$1::text::date WHERE account_id=$2 AND id=$3")
            .bind(&yesterday).bind(owner).bind(id).execute(&pool).await?;
        let mut late_retry = goal(&yesterday);
        late_retry.request_id = id;
        create(&pool, owner, late_retry, None).await?;
        assert!(matches!(create(&pool, owner, goal(&yesterday), None).await, Err(Error::Invalid)));
        let saved = list(&pool, owner).await?;
        assert_eq!(saved.len(), 1);
        assert!(saved[0].due);
        assert!(list(&pool, other).await?.is_empty());
        assert!(matches!(change(&pool, other, id, Action::Complete, None).await, Err(Error::Missing)));
        change(&pool, owner, id, Action::Complete, None).await?;
        let saved = list(&pool, owner).await?;
        assert!(saved[0].completed && !saved[0].due);
        sqlx::raw_sql(include_str!("../../../../../migrations/20261105144852_t02_web_sessions.sql"))
            .execute(&pool).await?;
        sqlx::raw_sql(include_str!("../../../../../migrations/20261105220221_t08_sessions.sql"))
            .execute(&pool).await?;
        sqlx::query("ALTER TABLE web_sessions ADD COLUMN authorization_generation bigint").execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
                     VALUES(sha256(repeat('a',64)::bytea),$1,repeat('b',64),'test',now()+interval '1 hour',now()+interval '1 hour',1),
                           (sha256(repeat('c',64)::bytea),$2,repeat('b',64),'test',now()+interval '1 hour',now()+interval '1 hour',1)")
            .bind(owner).bind(other).execute(&pool).await?;
        let app = crate::progress::web::router(pool.clone());
        use axum::{body::Body, http::{Request, StatusCode, header}};
        use tower::ServiceExt;
        let request_id = Uuid::now_v7();
        let create_path = "/en/account/journal";
        let delete_path = format!("{create_path}/goals/{request_id}");
        let body = format!("request_id={request_id}&kind=quest&title=Original&remind_on=");
        for (path, bearer, form, expected) in [
            (create_path, "a", body.clone(), StatusCode::SEE_OTHER),
            (&delete_path, "c", "action=delete".into(), StatusCode::NOT_FOUND),
            (&delete_path, "a", "action=delete".into(), StatusCode::SEE_OTHER),
            (create_path, "a", body.clone(), StatusCode::SEE_OTHER),
            (create_path, "a", body.replace("Original", "Changed"), StatusCode::BAD_REQUEST),
        ] {
            let response = app.clone().oneshot(Request::post(path)
                .header(header::COOKIE, format!("__Host-oteryn_session={}", bearer.repeat(64)))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={}&{form}", "b".repeat(64))))?).await?;
            assert_eq!(response.status(), expected);
            if path == delete_path && expected == StatusCode::SEE_OTHER {
                assert_eq!(list(&pool, owner).await?.len(), 1);
            }
        }
        assert_eq!(list(&pool, owner).await?.len(), 1, "a deleted goal must never reappear");
        for _ in 1..LIMIT {
            create(&pool, owner, goal(""), None).await?;
        }
        assert!(matches!(create(&pool, owner, goal(""), None).await, Err(Error::Limit)));
        change(&pool, owner, id, Action::Delete, None).await?;
        create(&pool, owner, goal(""), None).await?;
        sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1").bind(owner).execute(&pool).await?;
        assert!(matches!(create(&pool, owner, goal(""), None).await, Err(Error::Denied)));
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM pd_journal_goals WHERE account_id=$1")
            .bind(owner).fetch_one(&pool).await?;
        assert_eq!(remaining, 0);
        Ok::<_, Box<dyn std::error::Error>>(())
    }.await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}
