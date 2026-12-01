use super::*;

pub(super) async fn stored_typed_sanction(
    pool: &PgPool,
    owner: Uuid,
    profile: &str,
    local_only: bool,
    revision: i64,
) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO support_enforcement_decisions
            (id,account_id,character_id,profile,revision,command_revision,local_only,revoked,
             effective_at_ms,expires_at_ms,policy_revision,reason_code,public_reason)
         VALUES(uuidv7(),$1,uuidv7(),$2,$3,CASE WHEN NOT $4 THEN 1 END,$4,false,
             (extract(epoch FROM now()-interval '1 hour') * 1000)::bigint,
             (extract(epoch FROM now()+interval '1 hour') * 1000)::bigint,1,7,'Stored typed decision')
         RETURNING id",
    )
    .bind(owner)
    .bind(profile)
    .bind(revision)
    .bind(local_only)
    .fetch_one(pool)
    .await?)
}

async fn stored_n009_sanction(pool: &PgPool, owner: Uuid, kind: i16) -> Result<Uuid> {
    let id = Uuid::now_v7();
    let character = Uuid::now_v7();
    for reason in ["Previous N009 reason", "Stored N009 decision"] {
        sqlx::query(
            "SELECT support_sanction_export_append($1,$2,$3,$4,7,$5,
                (extract(epoch FROM now()-interval '1 hour') * 1000)::bigint,
                (extract(epoch FROM now()+interval '1 hour') * 1000)::bigint,false)",
        )
        .bind(id)
        .bind(owner)
        .bind(character)
        .bind(kind)
        .bind(reason)
        .execute(pool)
        .await?;
    }
    Ok(id)
}

async fn registered_appeal(pool: &PgPool, id: Uuid, owner: Uuid, typed: bool) -> TestResult {
    sqlx::query(
        "INSERT INTO support_appeal_workflows (sanction_id,owner_id,typed_enforcement)
         VALUES($1,$2,$3)",
    )
    .bind(id)
    .bind(owner)
    .bind(typed)
    .execute(pool)
    .await?;
    Ok(())
}

async fn session_for(
    pool: &PgPool,
    account: Uuid,
    csrf: &str,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let bearer = oteryn_identity::mfa::random_token()?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                  user_agent_summary,csrf_token,authorization_generation)
         SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','fixture',$3,native_security_generation
         FROM accounts WHERE id=$2",
    )
    .bind(oteryn_identity::mfa::digest(&bearer))
    .bind(account)
    .bind(csrf)
    .execute(pool)
    .await?;
    Ok(format!("__Host-oteryn_session={bearer}"))
}

async fn verified_report(pool: &PgPool, reporter: Uuid, target: Uuid) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,
                                    target_reference,verified_target_account_id)
         VALUES($1,uuidv7(),'player','conduct','Verified report',$2) RETURNING id",
    )
    .bind(reporter)
    .bind(target)
    .fetch_one(pool)
    .await?)
}

pub(super) async fn check_registered_sanction_links(
    pool: &PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
    cookie: &str,
    csrf: &str,
    owner: Uuid,
) -> TestResult {
    let mute = stored_n009_sanction(pool, owner, 1).await?;
    let jail = stored_n009_sanction(pool, owner, 2).await?;
    let unregistered = stored_n009_sanction(pool, owner, 1).await?;
    let other: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE id<>$1")
        .bind(owner)
        .fetch_one(pool)
        .await?;
    let wrong_owner = stored_n009_sanction(pool, owner, 2).await?;
    registered_appeal(pool, wrong_owner, other, false).await?;
    let foreign = stored_n009_sanction(pool, other, 1).await?;
    registered_appeal(pool, foreign, other, false).await?;
    registered_appeal(pool, mute, owner, false).await?;
    registered_appeal(pool, jail, owner, false).await?;
    let retained = verified_report(pool, owner, owner).await?;
    let typed = stored_typed_sanction(pool, owner, "MUTE", false, 2).await?;
    sqlx::query(
        "UPDATE player_reports SET status='actioned', public_outcome='Earlier outcome', processed_at=now(), enforcement_decision_id=$2 WHERE id=$1",
    )
    .bind(retained)
    .bind(typed)
    .execute(pool)
    .await?;
    // Upgrade with populated N009, workflow, and report link tables.
    oteryn_db::migrate(pool).await?;
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT enforcement_decision_id FROM player_reports WHERE id=$1"
        )
        .bind(retained)
        .fetch_one(pool)
        .await?,
        typed,
    );
    let owner_cookie = session_for(pool, owner, csrf).await?;
    let game_before = sanction_game_rows(pool).await?;
    let link_form = |id, version| {
        format!(
            "action=link_sanction&sanction={id}&lock_version={version}&reason=Reviewed&public_outcome=Resolved"
        )
    };
    for enabled in [true, false] {
        let app = configured_staff_router_from(pool.clone(), &|key| match key {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some(enabled.to_string()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" if enabled => Some(r#"["MUTE","JAIL"]"#.into()),
            _ => lookup(key),
        })
        .map_err(|error| error.to_string())?;
        for (id, lang) in [(mute, "pl"), (jail, "en")] {
            let enforcement = format!("/admin/moderation/enforcement/{id}");
            assert!(
                get_page(&app, &enforcement, cookie, lang)
                    .await?
                    .contains("Stored N009 decision")
            );
            let report = verified_report(pool, owner, owner).await?;
            for (session, token, requested, version, expected) in [
                (owner_cookie.as_str(), csrf, id, 1, StatusCode::FORBIDDEN),
                (cookie, "invalid", id, 1, StatusCode::FORBIDDEN),
                (cookie, csrf, unregistered, 1, StatusCode::NOT_FOUND),
                (cookie, csrf, wrong_owner, 1, StatusCode::NOT_FOUND),
            ] {
                assert_eq!(
                    staff_post(
                        app.clone(),
                        "staff.test",
                        session,
                        token,
                        "moderation/reports",
                        report,
                        &link_form(requested, version)
                    )
                    .await?,
                    expected,
                    "{lang} flag={enabled}, requested={requested}, version={version}"
                );
            }
            let send = || async {
                staff_post(
                    app.clone(),
                    "staff.test",
                    cookie,
                    csrf,
                    "moderation/reports",
                    report,
                    &link_form(id, 1),
                )
                .await
            };
            let (first, replay) = tokio::join!(send(), send());
            let statuses = [first?, replay?];
            assert!(statuses.contains(&StatusCode::SEE_OTHER), "{statuses:?}");
            assert!(statuses.contains(&StatusCode::CONFLICT), "{statuses:?}");
            assert_eq!(
                sqlx::query_as::<_, (String, i64, Option<Uuid>, Option<Uuid>, Option<Uuid>)>(
                    "SELECT status,lock_version,sanction_id,enforcement_decision_id,registered_sanction_id
                     FROM player_reports WHERE id=$1"
                ).bind(report).fetch_one(pool).await?,
                ("actioned".into(), 2, None, None, Some(id)),
            );
            let details = get_page(
                &app,
                &format!("/admin/moderation/reports/{report}"),
                cookie,
                lang,
            )
            .await?;
            assert!(details.contains(&format!("<code>{id}</code>")));
            let report_ui = crate::reports::configured_router(pool.clone());
            let reports = format!("/{lang}/support/reports");
            let owner_list = get_page(&report_ui, &reports, &owner_cookie, lang).await?;
            let owner_detail = get_page(
                &report_ui,
                &format!("{reports}/{report}"),
                &owner_cookie,
                lang,
            )
            .await?;
            assert!(!owner_list.contains(&id.to_string()));
            assert!(!owner_detail.contains(&id.to_string()));
            assert!(owner_detail.contains(&format!("href=\"/{lang}/account/sanctions\"")));
            assert_eq!(
                sqlx::query_scalar::<_, Vec<Uuid>>(
                    "SELECT array_agg((after->>'sanction_id')::uuid) FROM audit_log
                     WHERE target=$1 AND action='support.report_sanction_linked'"
                )
                .bind(report.to_string())
                .fetch_one(pool)
                .await?,
                [id]
            );
        }
    }
    let wrong_target = verified_report(pool, owner, owner).await?;
    let app =
        configured_staff_router_from(pool.clone(), lookup).map_err(|error| error.to_string())?;
    assert_eq!(
        staff_post(
            app,
            "staff.test",
            cookie,
            csrf,
            "moderation/reports",
            wrong_target,
            &link_form(foreign, 1)
        )
        .await?,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let disabled = configured_staff_router_from(pool.clone(), &|key| match key {
        "OTERYN_REPORTS_ENABLED" => Some("false".into()),
        _ => lookup(key),
    })
    .map_err(|error| error.to_string())?;
    let report = verified_report(pool, owner, owner).await?;
    assert_eq!(
        staff_post(
            disabled,
            "staff.test",
            cookie,
            csrf,
            "moderation/reports",
            report,
            &link_form(mute, 1)
        )
        .await?,
        StatusCode::NOT_FOUND,
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM player_reports WHERE id=$1")
            .bind(report)
            .fetch_one(pool)
            .await?,
        "submitted"
    );
    assert_eq!(sanction_game_rows(pool).await?, game_before);
    Ok(())
}

async fn sanction_game_rows(pool: &PgPool) -> Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT (SELECT count(*) FROM support_enforcement_commands),
                (SELECT count(*) FROM support_sanction_export_revisions WHERE kind IN (1,2))",
    )
    .fetch_one(pool)
    .await?)
}

async fn get_page(
    app: &Router,
    path: &str,
    cookie: &str,
    lang: &str,
) -> std::result::Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .header("cookie", cookie)
                .header("accept-language", lang)
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let page = String::from_utf8(to_bytes(response.into_body(), 512 * 1024).await?.to_vec())?;
    assert_eq!(status, StatusCode::OK, "{path}: {page}");
    Ok(page)
}

pub(super) async fn check_character_appeal_handoff(
    pool: &PgPool,
    lookup: &dyn Fn(&str) -> Option<String>,
    staff_cookie: &str,
    csrf: &str,
    reporter: Uuid,
    alternate: bool,
) -> TestResult {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let origin = "https://staff.test";
    let reporter_cookie = session_for(pool, reporter, csrf).await?;
    let configuration = |key: &str| match key {
        "OTERYN_ACCOUNT_MFA" | "OTERYN_ACCOUNT_LOGIN" => Some("true".into()),
        _ => lookup(key),
    };
    let staff = configured_staff_router_from(pool.clone(), &configuration)
        .map_err(|error| error.to_string())?;
    let account_ui = crate::appeals::router(pool.clone(), origin);
    let panel =
        crate::tickets::staff::configured_support_router_from(pool.clone(), origin, &configuration)
            .map_err(|error| error.to_string())?;
    let reports = crate::reports::configured_router(pool.clone());
    for (lang, kind) in [("pl", 1), ("en", 2)] {
        let target: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale)
             VALUES($1,'synthetic-hash','suspended',$2) RETURNING id",
        )
        .bind(format!("target-{lang}@example.invalid"))
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let owner_cookie = session_for(pool, target, csrf).await?;
        let (id, mut version, reason, typed) = if alternate && kind == 2 {
            let id = stored_n009_sanction(pool, target, kind).await?;
            registered_appeal(pool, id, target, false).await?;
            (id, 2, "Stored N009 decision", false)
        } else {
            let profile = if kind == 1 { "MUTE" } else { "JAIL" };
            let id = stored_typed_sanction(pool, target, profile, kind == 2, 3).await?;
            // The Game-backed row has a workflow, while the older local row
            // must initialize one in the same transaction as the first write.
            if kind == 1 {
                registered_appeal(pool, id, target, true).await?;
            }
            (id, 3, "Stored typed decision", true)
        };
        let game_before = sanction_game_rows(pool).await?;
        let report = verified_report(pool, reporter, target).await?;
        let link = format!(
            "action=link_sanction&sanction={id}&lock_version=1&reason=Reviewed&public_outcome=Resolved"
        );
        // Exercise a configured profile for the Game-backed decision, then
        // reopen the routes through the app with Game exchange disabled.
        let linking_staff = configured_staff_router_from(pool.clone(), &|key| match key {
            "PORTAL_GAME_ENFORCEMENT_ENABLED" => Some("true".into()),
            "PORTAL_GAME_ENFORCEMENT_PROFILES" => Some(r#"["MUTE","JAIL"]"#.into()),
            _ => configuration(key),
        })
        .map_err(|error| error.to_string())?;
        if !alternate {
            assert_eq!(
                staff_post(
                    linking_staff,
                    "staff.test",
                    staff_cookie,
                    csrf,
                    "moderation/reports",
                    report,
                    &link
                )
                .await?,
                StatusCode::SEE_OTHER
            );
        }
        let reports_page = get_page(
            &reports,
            &format!("/{lang}/support/reports/{report}"),
            &reporter_cookie,
            lang,
        )
        .await?;
        assert!(!reports_page.contains(&id.to_string()));
        if !alternate {
            check_report_export(pool, &reporter_cookie, report, id).await?;
        }
        let (app, list) = if alternate {
            (&panel, format!("/{lang}/support/appeals"))
        } else {
            let handoff = format!("/{lang}/account/sanctions");
            assert!(reports_page.contains(&format!("href=\"{handoff}\"")));
            (&account_ui, handoff)
        };
        let details = format!("{list}/{id}");
        let history = get_page(app, &list, &owner_cookie, lang).await?;
        assert!(
            history.contains(&format!("href=\"{details}\"")),
            "{details}"
        );
        assert!(
            !get_page(app, &list, &reporter_cookie, lang)
                .await?
                .contains(&id.to_string())
        );
        let detail = get_page(app, &details, &owner_cookie, lang).await?;
        assert!(detail.contains(reason));
        assert!(detail.contains(&format!("<html lang=\"{lang}\"")));
        if !alternate {
            let category = if lang == "pl" {
                "Blokada czatu"
            } else {
                "Jail"
            };
            assert!(detail.contains(&format!("<dd>{category}</dd>")));
        }
        assert!(detail.contains(&format!("name=\"version\" value=\"{version}\"")));
        assert!(!detail.contains("Previous N009 reason"));
        for session in [reporter_cookie.as_str(), staff_cookie] {
            assert_eq!(
                app.clone()
                    .oneshot(
                        Request::get(&details)
                            .header("cookie", session)
                            .body(Body::empty())?
                    )
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }

        let post = |path: &str, session: &str, token: &str, version, fields: &str| {
            let request = Request::post(path)
                .header("host", "staff.test")
                .header("cookie", session)
                .header("origin", origin)
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 8], 12345))))
                .body(Body::from(format!(
                    "_csrf={token}&version={version}{fields}"
                )));
            let app = app.clone();
            async move {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    app.oneshot(request?).await?.status(),
                )
            }
        };
        if alternate {
            let disabled = crate::tickets::staff::configured_support_router_from(
                pool.clone(),
                origin,
                &|key| {
                    if key == "OTERYN_ACCOUNT_MFA" {
                        Some("false".into())
                    } else {
                        configuration(key)
                    }
                },
            )
            .map_err(|error| error.to_string())?;
            let read_only = get_page(&disabled, &details, &owner_cookie, lang).await?;
            assert!(!read_only.contains("name=\"version\""));
            assert_eq!(
                disabled
                    .oneshot(Request::post(&details).body(Body::empty())?)
                    .await?
                    .status(),
                StatusCode::METHOD_NOT_ALLOWED
            );
        } else {
            let ack = format!("{details}/acknowledge");
            assert_eq!(
                post(&ack, &reporter_cookie, csrf, version, "").await?,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                post(&ack, &owner_cookie, "invalid", version, "").await?,
                StatusCode::FORBIDDEN
            );
            let (first, replay) = tokio::join!(
                post(&ack, &owner_cookie, csrf, version, ""),
                post(&ack, &owner_cookie, csrf, version, ""),
            );
            assert_eq!(first?, StatusCode::SEE_OTHER);
            assert_eq!(replay?, StatusCode::SEE_OTHER);
            version += 1;
        }
        let (submit_path, fields) = match (alternate, lang) {
            (true, _) => (details.clone(), "&message=Please+review"),
            (false, "pl") => (details.clone(), "&action=submit&message=Please+review"),
            _ => (format!("{details}/appeal"), "&message=Please+review"),
        };
        let (bad_fields, bad_status) = if lang == "pl" {
            (
                fields.trim_end_matches("Please+review"),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
        } else {
            (fields, StatusCode::CONFLICT)
        };
        let bad_version = if bad_status == StatusCode::CONFLICT {
            version - 1
        } else {
            version
        };
        for (session, token, sent_version, body, expected) in [
            (
                reporter_cookie.as_str(),
                csrf,
                version,
                fields,
                StatusCode::NOT_FOUND,
            ),
            (
                owner_cookie.as_str(),
                "invalid",
                version,
                fields,
                StatusCode::FORBIDDEN,
            ),
            (
                owner_cookie.as_str(),
                csrf,
                bad_version,
                bad_fields,
                bad_status,
            ),
            (
                owner_cookie.as_str(),
                csrf,
                version,
                fields,
                StatusCode::SEE_OTHER,
            ),
            (
                owner_cookie.as_str(),
                csrf,
                version,
                fields,
                StatusCode::CONFLICT,
            ),
        ] {
            assert_eq!(
                post(&submit_path, session, token, sent_version, body).await?,
                expected,
                "{lang}, {submit_path}, version={sent_version}"
            );
        }
        assert_eq!(
            sqlx::query_as::<_, (Uuid, String, String, i64, bool, bool)>(
                "SELECT owner_id,status,message,version,acknowledged,typed_enforcement
                 FROM support_appeal_workflows WHERE sanction_id=$1"
            )
            .bind(id)
            .fetch_one(pool)
            .await?,
            (
                target,
                "requested".into(),
                "Please review".into(),
                if alternate { 2 } else { 3 },
                !alternate,
                typed
            )
        );
        assert_eq!(sanction_game_rows(pool).await?, game_before);
        if alternate {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM audit_log WHERE target=$1 AND actor=$2
                     AND action='support.enforcement_appeal_submitted'"
                )
                .bind(id.to_string())
                .bind(target)
                .fetch_one(pool)
                .await?,
                1
            );
        }
        let queue = get_page(
            &staff,
            &format!("/admin/moderation/enforcement/{id}"),
            staff_cookie,
            lang,
        )
        .await?;
        assert!(queue.contains("Please review"));
        let form = format!(
            "lock_version={}&action=appeal&appeal_status=accepted&appeal_outcome=Overturned",
            version + 1
        );
        assert_eq!(
            staff_post(
                staff.clone(),
                "staff.test",
                &owner_cookie,
                csrf,
                "moderation/enforcement",
                id,
                &form
            )
            .await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            staff_post(
                staff.clone(),
                "staff.test",
                staff_cookie,
                csrf,
                "moderation/enforcement",
                id,
                &form
            )
            .await?,
            StatusCode::SEE_OTHER
        );
        let other_surface = if alternate {
            (&account_ui, format!("/{lang}/account/sanctions/{id}"))
        } else {
            (&panel, format!("/{lang}/support/appeals/{id}"))
        };
        let accepted = get_page(other_surface.0, &other_surface.1, &owner_cookie, lang).await?;
        assert!(accepted.contains("Overturned"));
        let reconciled = get_page(app, &details, &owner_cookie, lang).await?;
        assert!(reconciled.contains("Overturned"));
        assert!(!reconciled.contains("name=\"version\""));
        assert_eq!(sanction_game_rows(pool).await?.0, game_before.0);
    }
    Ok(())
}

async fn check_report_export(pool: &PgPool, cookie: &str, report: Uuid, id: Uuid) -> TestResult {
    use oteryn_identity::export::{ExportConfig, stream_download};
    let session = cookie
        .strip_prefix("__Host-oteryn_session=")
        .ok_or("no session")?;
    sqlx::query(
        "UPDATE web_sessions SET sudo_until=clock_timestamp()+interval '1 minute' WHERE id_hash=$1",
    )
    .bind(oteryn_identity::mfa::digest(session))
    .execute(pool)
    .await?;
    let body = stream_download(pool, &ExportConfig { enabled: true }, session)
        .await
        .map_err(|status| format!("export returned {status}"))?;
    let snapshot: serde_json::Value = serde_json::from_slice(&to_bytes(body, 1024 * 1024).await?)?;
    let reports = snapshot["player_reports"]
        .as_array()
        .ok_or("missing reports export")?;
    assert!(
        reports
            .iter()
            .any(|row| row["id"] == report.to_string() && row["status"] == "actioned")
    );
    assert!(!snapshot.to_string().contains(&id.to_string()));
    Ok(())
}

pub(super) async fn check_staff_character_appeal_queue(
    pool: &PgPool,
    app: &Router,
    staff_cookie: &str,
    csrf: &str,
    owner: Uuid,
    staff: Uuid,
) -> TestResult {
    let typed = stored_typed_sanction(pool, owner, "MUTE", false, 3).await?;
    let registered = stored_n009_sanction(pool, owner, 2).await?;
    let wrong_owner = stored_typed_sanction(pool, owner, "MUTE", true, 3).await?;
    for (id, owner, typed) in [
        (typed, owner, true),
        (registered, owner, false),
        (wrong_owner, staff, true),
    ] {
        sqlx::query(
            "INSERT INTO support_appeal_workflows(sanction_id,owner_id,status,message,typed_enforcement)
             VALUES($1,$2,'requested','Please review',$3)",
        )
        .bind(id)
        .bind(owner)
        .bind(typed)
        .execute(pool)
        .await?;
    }
    let path = "/admin/moderation/enforcement/appeals";
    let owner_cookie = session_for(pool, owner, csrf).await?;
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .header("cookie", owner_cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    for lang in ["pl", "en"] {
        let queue = get_page(app, path, staff_cookie, lang).await?;
        for id in [typed, registered] {
            assert!(queue.contains(&format!("href=\"/admin/moderation/enforcement/{id}\"")));
        }
        assert!(!queue.contains(&wrong_owner.to_string()));
    }
    Ok(())
}
