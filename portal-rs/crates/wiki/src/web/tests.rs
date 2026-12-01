#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../../../../test-support/rate_clock.rs"]
mod rate_clock;
use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use oteryn_admin::rbac::{AccountState, AccountStateUnavailable};
use oteryn_admin::web::StaffIdentity;
use sqlx::{AssertSqlSafe, postgres::PgPoolOptions};
use tower::ServiceExt;

#[derive(Clone, Debug)]
struct Identity {
    actor: Uuid,
    state: AccountState,
    mfa: bool,
}
impl StaffSession for Identity {
    async fn resolve(&self, _: &BrowserSession) -> Option<StaffIdentity> {
        Some(StaffIdentity {
            account: self.actor,
            mfa_satisfied: self.mfa,
        })
    }
}
impl AccountStateReader for Identity {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(&self, _: Uuid) -> Result<AccountState, AccountStateUnavailable> {
        Ok(self.state)
    }
}
struct Database {
    pool: PgPool,
    root: PgPool,
    schema: String,
    identity: Identity,
}
impl Database {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("t13_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema},pg_catalog");
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(AssertSqlSafe(path)).execute(c).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        rate_clock::install(&pool).await.unwrap();
        let identity = Identity {
            actor: Uuid::now_v7(),
            state: AccountState::Active,
            mfa: true,
        };
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(identity.actor).execute(&pool).await.unwrap();
        Some(Self {
            pool,
            root,
            schema,
            identity,
        })
    }
    fn context(&self) -> CheckContext {
        CheckContext {
            account: self.identity.actor,
            require_staff_mfa: true,
            mfa_verified: true,
            session_proof: None,
        }
    }
    fn repo(&self) -> Repository<Identity> {
        Repository::new(self.pool.clone(), self.identity.clone())
    }
    fn app(&self) -> Router {
        public_router(self.pool.clone()).merge(staff_router(
            self.pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            self.identity.clone(),
            self.identity.clone(),
        ))
    }
    async fn close(self) {
        self.pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.root)
        .await
        .unwrap();
        self.root.close().await;
    }
}
fn input() -> Vec<Translation> {
    ["pl", "en"]
        .into_iter()
        .map(|locale| Translation {
            locale: locale.into(),
            title: format!("Guide {locale}"),
            slug: "first-guide".into(),
            summary: "Editorial summary".into(),
            markdown: "## Hunting\n\nA **dragon** guide.".into(),
        })
        .collect()
}
async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 2_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}
async fn get(app: Router, path: &str) -> Response {
    app.oneshot(
        Request::get(path)
            .header("host", "staff.test")
            .extension(ConnectInfo(
                "127.0.0.1:1234".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}
async fn post(app: Router, path: &str, cookie: &str, token: &str, form: &str) -> Response {
    app.oneshot(
        Request::post(path)
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", cookie)
            .header("x-csrf-token", token)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn editor_session(app: &Router) -> (String, String) {
    let response = get(app.clone(), "/admin/wiki/articles/create").await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = body(response).await;
    let (_, field) = html.split_once("name=\"_csrf\" value=\"").unwrap();
    let (token, _) = field.split_once('"').unwrap();
    (cookie, token.to_owned())
}

fn maximal_article_form(token: &str) -> String {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("_csrf", token)
        .append_pair("note", &"📝".repeat(500))
        .append_pair("lock_version", "1");
    for (lang, character) in [("pl", "🗺"), ("en", "🐉")] {
        form.append_pair(&format!("{lang}_title"), &character.repeat(200))
            .append_pair(&format!("{lang}_slug"), &"a".repeat(160))
            .append_pair(&format!("{lang}_summary"), &character.repeat(1_000))
            .append_pair(&format!("{lang}_markdown"), &character.repeat(100_000));
    }
    form.finish()
}

async fn submit_editor_form(app: &Router, path: &str, cookie: &str, form: String) -> Response {
    app.clone()
        .oneshot(
            Request::post(path)
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn database_editor_saves_maximal_bilingual_article() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL test database");
    let app = db.app();
    let (cookie, token) = editor_session(&app).await;
    let form = maximal_article_form(&token);
    let response = submit_editor_form(&app, "/admin/wiki/articles", &cookie, form.clone()).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let path = location.strip_suffix("/edit").unwrap();
    let id = path.rsplit('/').next().unwrap().parse().unwrap();
    let response = submit_editor_form(&app, path, &cookie, form).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let (guide, translations) = db.repo().get(db.context(), id).await.unwrap();
    assert_eq!(guide.version, 2);
    assert_eq!(translations.len(), 2);
    for translation in translations {
        let character = if translation.locale == "pl" {
            "🗺"
        } else {
            "🐉"
        };
        assert_eq!(translation.markdown, character.repeat(100_000));
    }
    db.close().await;
}

#[tokio::test]
async fn database_editor_rejects_one_byte_over_wire_limit() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL test database");
    let app = db.app();
    let (cookie, token) = editor_session(&app).await;
    let mut form = maximal_article_form(&token);
    form.push_str("&padding=");
    // Allow the full editor form, including worst-case encoding and field overhead.
    let limit = 2_436_905;
    form.push_str(&"x".repeat(limit - form.len()));
    let mut oversize = form.clone();
    oversize.push('x');
    let path = "/admin/wiki/articles";
    assert_eq!(
        submit_editor_form(&app, path, &cookie, oversize)
            .await
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        submit_editor_form(&app, path, &cookie, form.clone())
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let transition = format!("/admin/wiki/articles/{}/submit-review", Uuid::nil());
    assert_eq!(
        submit_editor_form(&app, &transition, &cookie, form)
            .await
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    db.close().await;
}

#[tokio::test]
async fn database_editor_rejects_invalid_csrf_on_maximal_form() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL test database");
    let app = db.app();
    let (cookie, token) = editor_session(&app).await;
    let mut invalid_token = token.clone();
    invalid_token.replace_range(
        ..1,
        if invalid_token.starts_with('0') {
            "1"
        } else {
            "0"
        },
    );
    let response = submit_editor_form(
        &app,
        "/admin/wiki/articles",
        &cookie,
        maximal_article_form(&invalid_token),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let mut duplicate_token = maximal_article_form(&token);
    duplicate_token.push_str(&format!("&_csrf={token}"));
    let response = submit_editor_form(&app, "/admin/wiki/articles", &cookie, duplicate_token).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wiki_guides")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[test]
fn rules_rendering_and_localized_forms() {
    for lang in ["pl", "en"] {
        let html = Edit {
            lang,
            id: String::new(),
            version: 0,
            status: "draft".into(),
            values: input(),
            csrf: "test".into(),
            existing: false,
            entity_key: String::new(),
        }
        .render()
        .unwrap();
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"pl_markdown\""));
        assert!(html.contains("for=\"en_title\""));
        assert!(html.contains("op-input"));
        std::fs::write(format!("/tmp/t13-edit-{lang}.html"), &html).unwrap();
        for key in ["wiki", "save", "denied", "invalid", "draft", "conflict"] {
            assert!(!text(lang, key).is_empty());
        }
    }
    assert!(domain::translations(&input(), true).is_ok());
    assert!(domain::translations(&input()[..1], true).is_err());
    let mut bad = input();
    bad[0].slug = "../bad".into();
    assert!(domain::translations(&bad, false).is_err());
    for markdown in [
        "<script>alert(1)</script>",
        "<!-- comment -->",
        "[x](javascript:alert(1))",
        "[x](DATA :text/html,evil)",
    ] {
        let mut bad = input();
        bad[0].markdown = markdown.into();
        assert!(bad[0].validate(false).is_err());
    }
    let html = domain::render(
        "## Good\n\n**safe** [link](https://example.test) <img src=x onerror=alert(1)> [bad](javascript:alert(1))\n\n<script>alert(1)</script>\n\n![image](https://example.test/image)",
    );
    assert!(html.contains("<strong>safe</strong>"));
    assert!(html.contains("<h2>Good</h2>"));
    for forbidden in ["<script", "<img", "onerror", "href=\"javascript:"] {
        assert!(!html.contains(forbidden), "{html}");
    }
    for destination in [
        "http://example.test",
        "//example.test",
        "https://user:pass@example.test",
        "relative",
        "javascript:alert(1)",
    ] {
        let rendered = domain::render(&format!("[bad]({destination})"));
        assert!(!rendered.contains("href="), "{rendered}");
    }
    for destination in [
        "https://example.test/path",
        "/wiki/articles/first-guide",
        "#heading",
    ] {
        assert!(domain::render(&format!("[good]({destination})")).contains("href="));
    }
    assert!(Action::Publish.target("draft").is_err());
    assert!(Action::Submit.target("unknown").is_err());
    for (q, p) in [("x", 1), ("dragon", 0), ("dragon", 1001)] {
        assert!(domain::search(q, p).is_err());
    }
    assert_eq!(
        domain::search("  dragon  guide  ", 1).unwrap(),
        "dragon guide"
    );
}

#[tokio::test]
async fn database_editorial_lifecycle_and_restore() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let c = db.context();
    let public = PublicRepository::new(db.pool.clone());
    let id = repo
        .create(c, &input(), Some("oteryn:item.test"), "Initial guide")
        .await
        .unwrap();
    assert!(matches!(
        public.article("en", "first-guide").await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        repo.transition(c, id, 1, Action::Publish).await,
        Err(Error::Conflict)
    ));
    repo.transition(c, id, 1, Action::Submit).await.unwrap();
    repo.transition(c, id, 2, Action::Publish).await.unwrap();
    assert_eq!(
        public.article("en", "first-guide").await.unwrap().title,
        "Guide en"
    );
    assert_eq!(
        public.search("pl", "dragon", 1, false).await.unwrap().len(),
        1
    );
    assert!(matches!(
        repo.edit(c, id, 3, &input(), "").await,
        Err(Error::Conflict)
    ));
    repo.transition(c, id, 3, Action::Unpublish).await.unwrap();
    assert!(
        public
            .search("en", "dragon", 1, false)
            .await
            .unwrap()
            .is_empty()
    );
    let mut changed = input();
    changed[0].markdown = "New revision".into();
    repo.edit(c, id, 4, &changed, "Updated").await.unwrap();
    repo.transition(c, id, 5, Action::Submit).await.unwrap();
    repo.restore(c, id, 6, 1).await.unwrap();
    let (guide, values) = repo.get(c, id).await.unwrap();
    assert_eq!(guide.status, "draft");
    assert_eq!(values[0].markdown, input()[0].markdown);
    assert!(matches!(
        repo.transition(c, id, 7, Action::Publish).await,
        Err(Error::Conflict)
    ));
    assert_eq!(repo.history(c, id, None).await.unwrap().len(), 6);
    repo.transition(c, id, 7, Action::Submit).await.unwrap();
    repo.transition(c, id, 8, Action::Publish).await.unwrap();
    repo.transition(c, id, 9, Action::Archive).await.unwrap();
    assert!(matches!(
        public.article("pl", "first-guide").await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        repo.transition(c, id, 10, Action::Submit).await,
        Err(Error::Conflict)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1")
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 10);
    db.close().await;
}
#[tokio::test]
async fn database_refusals_bad_input_and_concurrent_edits() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let c = db.context();
    let mut unknown = db.identity.clone();
    unknown.state = AccountState::Ambiguous;
    assert!(
        Repository::new(db.pool.clone(), unknown)
            .create(c, &input(), None, "")
            .await
            .is_err()
    );
    let mut no_mfa = c;
    no_mfa.mfa_verified = false;
    assert!(repo.create(no_mfa, &input(), None, "").await.is_err());
    no_mfa = c;
    no_mfa.require_staff_mfa = false;
    assert!(repo.create(no_mfa, &input(), None, "").await.is_err());
    let editor = Uuid::now_v7();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('wiki_editor_test') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    for permission in ["admin.access", "wiki.access", "wiki.articles.manage"] {
        sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,$2)")
            .bind(role)
            .bind(permission)
            .execute(&db.pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(editor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    let editor_context = CheckContext {
        account: editor,
        ..c
    };
    assert!(
        repo.authorize(editor_context, Permission::ManageWikiArticles)
            .await
            .is_ok()
    );
    assert!(
        repo.authorize(editor_context, Permission::PublishWiki)
            .await
            .is_err()
    );
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='wiki.access.denied'",
    )
    .bind(editor)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(denied, 1);
    let mut stranger = c;
    stranger.account = Uuid::now_v7();
    assert!(repo.create(stranger, &input(), None, "").await.is_err());
    let mut bad = input();
    bad[0].markdown = "<b>raw</b>".into();
    assert!(matches!(
        repo.create(c, &bad, None, "").await,
        Err(Error::Invalid)
    ));
    let id = repo.create(c, &input()[..1], None, "").await.unwrap();
    repo.transition(c, id, 1, Action::Submit).await.unwrap();
    assert!(matches!(
        repo.transition(c, id, 2, Action::Publish).await,
        Err(Error::Invalid)
    ));
    let values = input();
    let (a, b) = tokio::join!(
        repo.edit(c, id, 2, &values, "A"),
        repo.edit(c, id, 2, &values, "B")
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(matches!(
        repo.create(c, &input(), None, "").await,
        Err(Error::Conflict)
    ));
    assert!(repo.restore(c, id, 3, 999).await.is_err());
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(c.account)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(repo.edit(c, id, 3, &input(), "").await.is_err());
    db.close().await;
}
#[tokio::test]
async fn database_history_immutable_and_audit_atomic() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let c = db.context();
    let id = repo.create(c, &input(), None, "").await.unwrap();
    repo.transition(c, id, 1, Action::Submit).await.unwrap();
    for sql in [
        "UPDATE wiki_revisions SET title='changed'",
        "DELETE FROM wiki_revisions",
        "UPDATE wiki_reviews SET action='publish'",
        "DELETE FROM wiki_reviews",
        "TRUNCATE wiki_revisions",
        "TRUNCATE wiki_reviews",
    ] {
        assert!(
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&db.pool)
                .await
                .is_err(),
            "{sql}"
        );
    }
    sqlx::raw_sql("CREATE FUNCTION fail_wiki_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'audit unavailable'; END; $$; CREATE TRIGGER fail_wiki_audit BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION fail_wiki_audit();").execute(&db.pool).await.unwrap();
    assert!(repo.transition(c, id, 2, Action::Publish).await.is_err());
    assert_eq!(repo.get(c, id).await.unwrap().0.status, "in_review");
    assert!(repo.edit(c, id, 2, &input(), "").await.is_err());
    assert_eq!(repo.history(c, id, None).await.unwrap().len(), 2);
    db.close().await;
}
#[tokio::test]
async fn database_browser_create_review_publish_and_csrf() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let app = db.app();
    let response = get(app.clone(), "/admin/wiki/articles/create").await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = body(response).await;
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let form = "pl_title=Poradnik&pl_slug=poradnik&pl_summary=Opis&pl_markdown=Dragon&en_title=Guide&en_slug=guide&en_summary=Summary&en_markdown=Dragon";
    assert_eq!(
        post(app.clone(), "/admin/wiki/articles", &cookie, "wrong", form)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = post(app.clone(), "/admin/wiki/articles", &cookie, token, form).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let edit = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    let id = edit.split('/').nth(4).unwrap();
    assert_eq!(
        get(app.clone(), "/en/wiki/articles/guide").await.status(),
        StatusCode::NOT_FOUND
    );
    for (action, version) in [("submit-review", 1), ("publish", 2)] {
        assert_eq!(
            post(
                app.clone(),
                &format!("/admin/wiki/articles/{id}/{action}"),
                &cookie,
                token,
                &format!("lock_version={version}")
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }
    let response = get(app.clone(), "/en/wiki/articles/guide").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("content-security-policy"));
    assert!(body(response).await.contains("Dragon"));
    assert_eq!(
        get(app.clone(), "/pl/wiki/search?q=Dragon").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(app.clone(), "/en/wiki/search?q=dragon&page=bad")
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            app.clone(),
            &format!("/admin/wiki/articles/{id}/publish"),
            &cookie,
            token,
            "lock_version=bad"
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get(app.clone(), "/en/wiki/search?q=x").await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(
            app.clone(),
            &format!("/admin/wiki/articles/{id}/unpublish"),
            &cookie,
            token,
            "lock_version=1"
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        get(app.clone(), &format!("/admin/wiki/articles/{id}/revisions"))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        get(
            app.clone(),
            &format!("/admin/wiki/articles/{id}/preview/pl")
        )
        .await
        .status(),
        StatusCode::OK
    );
    db.close().await;
}
#[tokio::test]
async fn database_bound_publication_refuses_duplicate_and_retries_after_unpublish() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let repo = db.repo();
    let app = db.app();
    let (cookie, token) = editor_session(&app).await;
    let version = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO world_versions(id,source_commit,status) VALUES($1,repeat('a',40),'ready')",
    )
    .bind(version)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(version)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES($1,'Item','fixture','{\"name\":\"Fixture item\"}',true)")
        .bind(version)
        .execute(&db.pool)
        .await
        .unwrap();
    oteryn_world::WorldStore::new(
        db.pool.clone(),
        oteryn_world::WorldOptions { enabled: true },
    )
    .allow("Item", "fixture")
    .await
    .unwrap();
    let context = db.context();
    let incumbent = repo
        .create(context, &input(), Some("items:fixture"), "")
        .await
        .unwrap();
    let mut replacement = input();
    for value in &mut replacement {
        value.slug = "replacement-guide".into();
    }
    let candidate = repo.create(context, &replacement, None, "").await.unwrap();
    let path = format!("/admin/wiki/articles/{candidate}");
    let form = "lock_version=1&entity_key=items%3Afixture&pl_title=Guide+pl&pl_slug=replacement-guide&pl_summary=Opis&pl_markdown=Zastepczy+opis&en_title=Guide&en_slug=replacement-guide&en_summary=Summary&en_markdown=Replacement+prose";
    assert_eq!(
        post(app.clone(), &path, &cookie, &token, form)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let submit = |app, id, version| {
        let path = format!("/admin/wiki/articles/{id}/submit-review");
        let form = format!("lock_version={version}");
        let (cookie, token) = (&cookie, &token);
        async move { post(app, &path, cookie, token, &form).await.status() }
    };
    assert_eq!(
        submit(app.clone(), incumbent, 1).await,
        StatusCode::SEE_OTHER
    );
    let publish = |app, id, version| {
        let path = format!("/admin/wiki/articles/{id}/publish");
        let form = format!("lock_version={version}");
        let (cookie, token) = (&cookie, &token);
        async move { post(app, &path, cookie, token, &form).await }
    };
    assert_eq!(
        publish(app.clone(), incumbent, 2).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        submit(app.clone(), candidate, 2).await,
        StatusCode::SEE_OTHER
    );
    let response = publish(app.clone(), candidate, 3).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(
        body(response)
            .await
            .contains("already has a published guide")
    );
    let guide = repo.get(context, candidate).await.unwrap().0;
    assert_eq!((guide.version, guide.status.as_str()), (3, "in_review"));
    let count: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM wiki_reviews WHERE guide_id=$1 AND action='publish')
              + (SELECT count(*) FROM audit_log WHERE target=$1::uuid::text AND action='wiki.publish')",
    )
    .bind(candidate)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 0);
    assert_bound_public_reads(
        &db.pool,
        "first-guide",
        "replacement-guide",
        ["dragon", "dragon"],
    )
    .await;
    let list = body(get(app.clone(), "/admin/wiki").await).await;
    assert!(list.contains(&format!("{candidate}/edit")));
    let edit = body(get(app.clone(), &format!("{path}/edit")).await).await;
    assert!(edit.contains(&format!("{path}/publish")));

    for (suffix, form) in [
        ("return-draft", "lock_version=3"),
        ("revisions/2/restore", "lock_version=4"),
        ("submit-review", "lock_version=5"),
    ] {
        assert_eq!(
            post(
                app.clone(),
                &format!("{path}/{suffix}"),
                &cookie,
                &token,
                form
            )
            .await
            .status(),
            StatusCode::SEE_OTHER
        );
    }
    let restarted = db.app();
    assert_eq!(
        publish(restarted.clone(), candidate, 6).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            restarted.clone(),
            &format!("/admin/wiki/articles/{incumbent}/unpublish"),
            &cookie,
            &token,
            "lock_version=3",
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        publish(restarted.clone(), candidate, 6).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        publish(restarted, candidate, 6).await.status(),
        StatusCode::CONFLICT
    );
    let guide = repo.get(context, candidate).await.unwrap().0;
    assert_eq!(
        (guide.version, guide.revision_version, guide.status.as_str()),
        (7, 5, "published")
    );
    assert_bound_public_reads(
        &db.pool,
        "replacement-guide",
        "first-guide",
        ["Zastepczy opis", "Replacement prose"],
    )
    .await;
    db.close().await;
}

async fn assert_bound_public_reads(
    pool: &PgPool,
    published: &str,
    unpublished: &str,
    prose: [&str; 2],
) {
    for enabled in [true, false] {
        let app = crate::entities::mount(
            public_router(pool.clone()),
            crate::entities::EntityState::new(pool.clone(), enabled),
        )
        .merge(oteryn_web::search::routes(
            oteryn_web::search::SearchState {
                pool: pool.clone(),
                world: None,
                characters: None,
            },
        ));
        for (lang, prose) in ["pl", "en"].into_iter().zip(prose) {
            let items = format!("/{lang}/wiki/items");
            let entity = format!("{items}/fixture");
            let article = format!("/{lang}/wiki/articles/{published}");
            let hidden_article = format!("/{lang}/wiki/articles/{unpublished}");
            let response = get(app.clone(), &entity).await;
            let list = get(app.clone(), &items).await;
            let home = get(app.clone(), &format!("/{lang}/wiki")).await;
            assert_eq!(home.status(), StatusCode::OK);
            let home = body(home).await;
            assert!(home.contains(&article));
            assert!(!home.contains(&hidden_article));
            if enabled {
                assert_eq!(response.status(), StatusCode::OK);
                assert!(body(response).await.contains(prose));
                assert_eq!(list.status(), StatusCode::OK);
                assert!(body(list).await.contains(&entity));
                assert!(home.contains(&entity));
            } else {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                assert_eq!(list.status(), StatusCode::NOT_FOUND);
                assert!(!home.contains(&items));
            }
            let response = get(app.clone(), &article).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(body(response).await.contains(prose));
            assert_eq!(
                get(app.clone(), &hidden_article).await.status(),
                StatusCode::NOT_FOUND,
            );
            for path in [
                format!("/{lang}/wiki/search?q=Guide"),
                format!("/{lang}/search?kind=wiki&q=Guide"),
            ] {
                let response = get(app.clone(), &path).await;
                assert_eq!(response.status(), StatusCode::OK);
                let search = body(response).await;
                assert!(search.contains(&article), "{path}");
                assert!(!search.contains(&hidden_article));
            }
        }
    }
}

#[tokio::test]
async fn database_bound_publications_serialize_across_publishers_and_retry_after_archive() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = Database::open().await.expect("PostgreSQL required");
    let binding = format!("items:{}", "ż".repeat(256));
    let repo = db.repo();
    let context = db.context();
    let create = |slug: &'static str| {
        let (repo, binding) = (&repo, &binding);
        async move {
            let mut values = input();
            for value in &mut values {
                value.slug = slug.into();
            }
            let id = repo
                .create(context, &values, Some(binding), "")
                .await
                .unwrap();
            repo.transition(context, id, 1, Action::Submit)
                .await
                .unwrap();
            id
        }
    };
    let first = create("first-guide").await;
    let second = create("second-guide").await;
    let first_app = db.app();
    let (first_cookie, first_token) = editor_session(&first_app).await;
    db.identity.actor = Uuid::now_v7();
    let second_app = db.app();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('wiki_test_editor') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,'wiki.access'),($1,'wiki.articles.manage')")
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(db.identity.actor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    let (second_cookie, second_token) = editor_session(&second_app).await;
    let first_publish = format!("/admin/wiki/articles/{first}/publish");
    let second_publish = format!("/admin/wiki/articles/{second}/publish");
    assert_eq!(
        post(
            second_app.clone(),
            &second_publish,
            &second_cookie,
            &second_token,
            "lock_version=2"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            first_app.clone(),
            &first_publish,
            &first_cookie,
            "wrong",
            "lock_version=2"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            first_app.clone(),
            &first_publish,
            &first_cookie,
            &first_token,
            "lock_version=bad"
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'wiki.publish')")
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        post(
            first_app.clone(),
            &first_publish,
            &first_cookie,
            &first_token,
            "lock_version=2"
        ),
        post(
            second_app,
            &second_publish,
            &second_cookie,
            &second_token,
            "lock_version=2"
        )
    );
    let (winner, loser) = if left.status() == StatusCode::SEE_OTHER {
        assert_eq!(right.status(), StatusCode::CONFLICT);
        (first, second)
    } else {
        assert_eq!(left.status(), StatusCode::CONFLICT);
        assert_eq!(right.status(), StatusCode::SEE_OTHER);
        (second, first)
    };
    assert_eq!(
        repo.get(context, winner).await.unwrap().0.status,
        "published"
    );
    assert_eq!(
        repo.get(context, loser).await.unwrap().0.status,
        "in_review"
    );
    assert_eq!(
        post(
            first_app.clone(),
            &format!("/admin/wiki/articles/{winner}/archive"),
            &first_cookie,
            &first_token,
            "lock_version=3"
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            first_app,
            &format!("/admin/wiki/articles/{loser}/publish"),
            &first_cookie,
            &first_token,
            "lock_version=2"
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        repo.get(context, winner).await.unwrap().0.status,
        "archived"
    );
    assert_eq!(
        repo.get(context, loser).await.unwrap().0.status,
        "published"
    );
    db.close().await;
}

#[tokio::test]
async fn database_public_search_locale_pagination_and_throttling() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let c = db.context();
    let id = repo.create(c, &input(), None, "").await.unwrap();
    repo.transition(c, id, 1, Action::Submit).await.unwrap();
    repo.transition(c, id, 2, Action::Publish).await.unwrap();
    let public = PublicRepository::new(db.pool.clone());
    assert_eq!(
        public.search("en", "dragon", 1, false).await.unwrap().len(),
        1
    );
    assert!(
        public
            .search("en", "dragon", 2, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(public.search("en", "", 1, false).await.unwrap().is_empty());
    assert!(
        public
            .search("en", "' OR true --", 1, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(public.article("de", "first-guide").await.is_err());
    let app = db.app();
    for _ in 0..30 {
        assert_eq!(
            get(app.clone(), "/en/wiki/search?q=dragon").await.status(),
            StatusCode::OK
        );
    }
    let response = get(app.clone(), "/en/wiki/search?q=dragon").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key("retry-after"));
    assert_eq!(
        get(app.clone(), "/pl/wiki/search?q=dragon").await.status(),
        StatusCode::OK
    );
    db.close().await;
}
#[tokio::test]
async fn staff_host_flag_and_unknown_identity_deny_without_database() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let identity = Identity {
        actor: Uuid::now_v7(),
        state: AccountState::Unknown,
        mfa: false,
    };
    let app = staff_router(
        pool.clone(),
        PanelConfig {
            admin_panel: false,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity.clone(),
    );
    assert_eq!(
        get(app, "/admin/wiki").await.status(),
        StatusCode::NOT_FOUND
    );
    let app = staff_router(
        pool,
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        identity,
    );
    assert_eq!(
        get(app, "/admin/wiki").await.status(),
        StatusCode::FORBIDDEN
    );
}

#[test]
fn revision_source_scroll_region_is_keyboard_reachable() -> Result<(), askama::Error> {
    for lang in ["pl", "en"] {
        let html = History {
            lang,
            id: Uuid::now_v7(),
            version: 1,
            older: 0,
            rows: vec![Revision {
                version: 1,
                locale: lang.into(),
                title: "Guide".into(),
                slug: "guide".into(),
                summary: "Summary".into(),
                markdown: "long source line ".repeat(40),
                editor: Uuid::now_v7(),
                change_note: "Browser qualification".into(),
                source_version: None,
            }],
            csrf: "test-csrf".into(),
            editable: true,
            has_restore_permission: true,
        }
        .render()?;
        assert!(html.contains("<pre class=\"op-table-wrap\" tabindex=\"0\">"));
    }
    Ok(())
}

#[tokio::test]
async fn database_history_pages_bound_response_and_retain_older_revisions() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let context = db.context();
    let mut values = input();
    for value in &mut values {
        value.markdown = "history source ".repeat(1000);
    }
    let id = repo
        .create(context, &values, None, "initial")
        .await
        .unwrap();
    // Vary locale counts to ensure page boundaries never split a snapshot.
    for version in 1..24 {
        let count = if version % 3 == 0 { 1 } else { 2 };
        repo.edit(context, id, version, &values[..count], "edit")
            .await
            .unwrap();
    }
    let mut uri = format!("/admin/wiki/articles/{id}/revisions");
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let response = get(db.app(), &uri).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(html.matches("<article ").count() <= 20);
        assert!(
            html.len() < 400_000,
            "history page must have bounded source bytes"
        );
        let before = uri
            .split("?before=")
            .nth(1)
            .map(|v| v.parse::<i64>().unwrap());
        let rows = repo.history(context, id, before).await.unwrap();
        for row in rows {
            assert!(seen.insert((row.version, row.locale)), "duplicate revision");
        }
        let Some(next) = html.split("rel=\"next\" href=\"").nth(1) else {
            break;
        };
        uri = next.split('"').next().unwrap().replace("&amp;", "&");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM wiki_revisions WHERE guide_id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(seen.len() as i64, count);
    assert!(seen.contains(&(1, "en".into())));
    db.close().await;
    eprintln!(
        "database_history_pages_bound_response_and_retain_older_revisions duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn database_queued_create_edit_restore_recheck_revocation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    for operation in 0..3 {
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin' ON CONFLICT DO NOTHING").bind(db.identity.actor).execute(&db.pool).await.unwrap();
        let repo = db.repo();
        let context = db.context();
        let mut initial = input();
        for value in &mut initial {
            value.slug = format!("guide-{operation}");
        }
        let id = repo.create(context, &initial, None, "").await.unwrap();
        let mut blocker = db.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(20261105220206)")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        let task = tokio::spawn(async move {
            match operation {
                0 => {
                    let mut fresh = input();
                    for value in &mut fresh {
                        value.slug = "new-guide".into();
                    }
                    repo.create(context, &fresh, None, "").await.map(|_| ())
                }
                1 => repo.edit(context, id, 1, &input(), "").await,
                _ => repo.restore(context, id, 1, 1).await,
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock' AND query='SELECT pg_advisory_xact_lock(20261105220206)')").bind(blocker_pid).fetch_one(&db.root).await.unwrap();
                if waiting { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let mut writer = db.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(71010)")
            .execute(&mut *writer)
            .await
            .unwrap();
        sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
            .bind(context.account)
            .execute(&mut *writer)
            .await
            .unwrap();
        writer.commit().await.unwrap();
        blocker.commit().await.unwrap();
        assert!(matches!(
            task.await.unwrap(),
            Err(Error::Authorization(oteryn_admin::rbac::Error::Denied))
        ));
        let version: i64 = sqlx::query_scalar("SELECT version FROM wiki_guides WHERE id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(version, 1);
    }
    db.close().await;
    eprintln!(
        "database_queued_create_edit_restore_recheck_revocation duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_pagination_wiki_ceiling() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open()
        .await
        .expect("PORTAL_TEST_DATABASE_URL required");
    sqlx::query("INSERT INTO wiki_guides(id,status,published_at) SELECT uuidv7(),'published',now() FROM generate_series(1,12000)").execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note) SELECT uuidv7(),id,1,'en','Boundary guide','boundary-'||row_number() OVER (), 'Boundary summary','Boundary article',id,'Pagination fixture' FROM wiki_guides").execute(&db.pool).await.unwrap();
    for path in ["/en/wiki?page=1000", "/en/wiki/search?q=Boundary&page=1000"] {
        let response = get(db.app(), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert_eq!(html.matches("<article").count(), 12);
        assert!(!html.contains("value=\"1001\""));
    }
    db.close().await;
    eprintln!(
        "postgres_pagination_wiki_ceiling duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn history_exact_ten_snapshots_has_no_older_control() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let context = db.context();
    let values = input();
    let id = repo
        .create(context, &values, None, "initial")
        .await
        .unwrap();
    for version in 1..10 {
        repo.edit(context, id, version, &values, "edit")
            .await
            .unwrap();
    }
    let response = get(db.app(), &format!("/admin/wiki/articles/{id}/revisions")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!body(response).await.contains("rel=\"next\""));
    db.close().await;
    eprintln!(
        "history_exact_ten_snapshots_has_no_older_control: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_wiki_rechecks_live_session_after_account_wait() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let mut context = db.context();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'wiki-session-password','active','en',now())").bind(context.account).bind(format!("{}@example.invalid",context.account)).execute(&db.pool).await.unwrap();
    context.session_proof = Some(
        crate::test_staff::proof(&db.pool, context.account)
            .await
            .unwrap(),
    );
    let repo = Repository::new(
        db.pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(db.pool.clone()),
    );
    let result =
        crate::test_staff::race_session_revocation(&db.pool, context.account, async move {
            repo.create(context, &input(), None, "Session regression")
                .await
        })
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(Error::Authorization(oteryn_admin::rbac::Error::Denied))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wiki_guides")
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        0
    );
    db.close().await;
    eprintln!(
        "postgres_a3_wiki_rechecks_live_session_after_account_wait duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn postgres_a3_wiki_edit_and_restore_wait_before_fence() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let db = Database::open().await.expect("PostgreSQL required");
    let mut context = db.context();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'wiki-session-password','active','en',now())").bind(context.account).bind(format!("{}@example.invalid",context.account)).execute(&db.pool).await.unwrap();
    context.session_proof = Some(
        crate::test_staff::proof(&db.pool, context.account)
            .await
            .unwrap(),
    );
    let repo = Repository::new(
        db.pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(db.pool.clone()),
    );
    let id = repo
        .create(context, &input(), None, "Resource ordering")
        .await
        .unwrap();
    for restore in [false, true] {
        let mut blocker = db.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM wiki_guides WHERE id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        let repo = Repository::new(
            db.pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(db.pool.clone()),
        );
        let task = tokio::spawn(async move {
            if restore {
                repo.restore(context, id, 2, 1).await
            } else {
                repo.edit(context, id, 1, &input(), "Ordered edit").await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2),async {
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *blocker).await.unwrap();
                let waiting:bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datid=(SELECT oid FROM pg_database WHERE datname=current_database()) AND $1=ANY(pg_blocking_pids(pid)))").bind(pid).fetch_one(&mut *blocker).await.unwrap();
                if waiting { break; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(71010)")
                .fetch_one(&mut *blocker)
                .await
                .unwrap(),
            "guide wait retained the global fence"
        );
        blocker.commit().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    db.close().await;
    eprintln!(
        "postgres_a3_wiki_edit_and_restore_wait_before_fence duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn edit_form_requires_manage_wiki_articles() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut db) = Database::open().await else {
        return;
    };
    let id = db
        .repo()
        .create(db.context(), &input(), None, "")
        .await
        .unwrap();
    db.identity.actor = Uuid::now_v7();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('wiki_reader_test') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.access'),($1,'wiki.access')")
        .bind(role).execute(&db.pool).await.unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(db.identity.actor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        get(db.app(), "/admin/wiki/articles").await.status(),
        StatusCode::OK
    );
    let response = get(db.app(), &format!("/admin/wiki/articles/{id}/edit")).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    db.close().await;
}

#[test]
fn translation_rejects_postgres_incompatible_text() {
    assert!(domain::translations(&input(), true).is_ok());
    let mut values = input();
    values[0].title.push('\0');
    assert!(matches!(values[0].validate(false), Err(Error::Invalid)));
    let mut values = input();
    values[0].summary.push('\0');
    assert!(matches!(values[0].validate(true), Err(Error::Invalid)));
    let mut values = input();
    values[1].markdown.push('\0');
    assert!(matches!(
        domain::translations(&values, true),
        Err(Error::Invalid)
    ));
}

#[tokio::test]
async fn staff_index_pages_past_guides_with_identical_update_times() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO wiki_guides(id) SELECT uuidv7() FROM generate_series(1,101) RETURNING id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    let mut ids = ids;
    ids.sort_unstable();
    for path in ["/admin/wiki", "/admin/wiki/articles"] {
        let first = get(db.app(), path).await;
        assert_eq!(first.status(), StatusCode::OK);
        let html = body(first).await;
        assert!(html.contains(&format!("{}/edit", ids[99])));
        assert!(!html.contains(&format!("{}/edit", ids[100])));
        let next = html
            .split("rel=\"next\" href=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("next link")
            .replace("&amp;", "&");
        let second = get(db.app(), &format!("{path}{next}")).await;
        assert_eq!(second.status(), StatusCode::OK);
        let html = body(second).await;
        assert!(html.contains(&format!("{}/edit", ids[100])));
        assert!(!html.contains(&format!("{}/edit", ids[99])));
        assert!(!html.contains("rel=\"next\""));
        assert_eq!(
            get(db.app(), &format!("{path}?before=invalid"))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        db.app()
            .oneshot(
                Request::get("/admin/wiki")
                    .header("host", "public.test")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    db.close().await;
}

#[tokio::test]
async fn editorial_binding_accepts_the_full_world_key() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let repo = db.repo();
    let context = db.context();
    let key = "ż".repeat(256);
    let binding = format!("achievements:{key}");
    let overlong = format!("{binding}x");
    assert!(matches!(
        repo.create(context, &input(), Some(&overlong), "").await,
        Err(Error::Invalid)
    ));
    let id = repo
        .create(context, &input(), Some(&binding), "")
        .await
        .unwrap();
    assert_eq!(
        repo.get(context, id).await.unwrap().0.entity_key.as_deref(),
        Some(binding.as_str())
    );
    let form = body(get(db.app(), &format!("/admin/wiki/articles/{id}/edit")).await).await;
    assert!(form.contains("maxlength=\"525\""));
    assert!(form.contains(&format!("value=\"{binding}\"")));
    db.close().await;
}

#[tokio::test]
async fn edit_form_saves_and_validates_entity_binding() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let context = db.context();
    let id = repo.create(context, &input(), None, "").await.unwrap();
    let path = format!("/admin/wiki/articles/{id}");
    let edit_path = format!("{path}/edit");
    let app = db.app();
    let response = get(app.clone(), &edit_path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = body(response).await;
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let form = "pl_title=Poradnik&pl_slug=poradnik&pl_summary=Opis&pl_markdown=Dragon&en_title=Guide&en_slug=guide&en_summary=Summary&en_markdown=Dragon";
    let binding = "creatures:dragon";
    let bind = format!("{form}&lock_version=1&entity_key={binding}");
    assert_eq!(
        post(app.clone(), &path, &cookie, token, &bind)
            .await
            .status(),
        StatusCode::SEE_OTHER
    );
    let guide = repo.get(context, id).await.unwrap().0;
    assert_eq!(guide.entity_key.as_deref(), Some(binding));
    let html = body(get(app.clone(), &edit_path).await).await;
    assert!(html.contains("name=\"entity_key\""));
    assert!(html.contains(&format!("value=\"{binding}\"")));

    let invalid = format!("{form}&lock_version=2&entity_key={}", "x".repeat(257));
    assert_eq!(
        post(app.clone(), &path, &cookie, token, &invalid)
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let guide = repo.get(context, id).await.unwrap().0;
    assert_eq!(guide.version, 2);
    assert_eq!(guide.entity_key.as_deref(), Some(binding));

    let clear = format!("{form}&lock_version=2&entity_key=");
    assert_eq!(
        post(app, &path, &cookie, token, &clear).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(repo.get(context, id).await.unwrap().0.entity_key, None);
    db.close().await;
}

#[tokio::test]
async fn game_evidence_status_uses_the_wiki_staff_guard() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(mut db) = Database::open().await else {
        return;
    };
    let path = "/admin/wiki/game-evidence";
    let listed = get(db.app(), "/admin/wiki").await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert!(body(listed).await.contains(path));

    let response = get(db.app(), path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(body(response).await.contains("Game evidence status"));

    db.identity.actor = Uuid::now_v7();
    assert_eq!(get(db.app(), path).await.status(), StatusCode::FORBIDDEN);
    db.close().await;
}

#[tokio::test]
async fn database_revision_list_only_offers_restore_for_eligible_staff_and_articles() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("PostgreSQL required");
    let repo = db.repo();
    let context = db.context();
    let editor = Uuid::now_v7();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('wiki_history_editor') RETURNING id")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission)
         VALUES($1,'admin.access'),($1,'wiki.access'),($1,'wiki.articles.manage')",
    )
    .bind(role)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(editor)
        .bind(role)
        .execute(&db.pool)
        .await
        .unwrap();

    let config = PanelConfig {
        admin_panel: true,
        host: "staff.test".into(),
    };
    let editor = Identity {
        actor: editor,
        ..db.identity.clone()
    };
    let editor = staff_router(db.pool.clone(), config, editor.clone(), editor);
    let publisher = db.app();
    let id = repo.create(context, &input(), None, "").await.unwrap();
    let path = format!("/admin/wiki/articles/{id}/revisions");
    let mut visibility = Vec::new();
    for (index, action) in [Action::Submit, Action::Publish, Action::Archive]
        .into_iter()
        .map(Some)
        .chain([None])
        .enumerate()
    {
        let mut visible = Vec::new();
        for app in [&publisher, &editor] {
            let response = get(app.clone(), &path).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await;
            assert!(html.contains("Guide en"));
            visible.push(html.contains(&format!("{path}/1/restore")));
        }
        visibility.push(visible);
        if let Some(action) = action {
            repo.transition(context, id, index as i64 + 1, action)
                .await
                .unwrap();
        }
    }
    db.close().await;
    assert_eq!(
        visibility,
        [
            vec![true, false],
            vec![true, false],
            vec![false, false],
            vec![false, false],
        ]
    );
}
