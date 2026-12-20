#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "../../../../test-support/rate_clock.rs"]
mod rate_clock;
use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use oteryn_admin::rbac::{AccountState, AccountStateUnavailable, Error as RbacError};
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
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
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

async fn get_with_saved_language(app: &Router, path: &str, saved: &str) -> Response {
    app.clone()
        .oneshot(
            Request::get(path)
                .header(header::COOKIE, format!("portal_language={saved}"))
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn wiki_locale_refusals_vary_on_the_saved_language() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let articles = public_router(pool.clone());
    let mounted = crate::entities::mount(
        articles.clone(),
        crate::entities::EntityState::new(pool, false),
    );

    let negotiated = "Accept-Language, Cookie";
    for (app, path, lang, vary) in [
        (&articles, "/wiki/articles/INVALID", "pl", negotiated),
        (&mounted, "/wiki/articles/INVALID", "pl", negotiated),
        (&mounted, "/wiki/creatures/dragon", "pl", negotiated),
        (
            &mounted,
            "/en/wiki/articles/INVALID",
            "en",
            "Accept-Language",
        ),
    ] {
        let response = get_with_saved_language(app, path, "pl").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(response.headers()[header::VARY], vary, "{path}");
        assert!(
            body(response)
                .await
                .contains(&format!(r#"<html lang="{lang}""#)),
            "{path}"
        );
    }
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
    let path = location
        .split_once('?')
        .unwrap()
        .0
        .strip_suffix("/edit")
        .unwrap();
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
            alternate: "/admin/wiki/articles/create?lang=en",
            id: String::new(),
            version: 0,
            status: "draft".into(),
            values: input(),
            csrf: "test".into(),
            existing: false,
            preview_pl: false,
            preview_en: false,
            entity_key: String::new(),
            can_publish: false,
            binding_error: false,
            note: String::new(),
        }
        .render()
        .unwrap();
        assert!(html.contains("width=device-width"));
        assert!(html.contains("for=\"pl_markdown\""));
        assert!(html.contains("for=\"en_title\""));
        assert!(html.contains("op-input"));
        assert!(!html.contains("/preview/"));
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
        .create(c, &input(), Some("items:oteryn:item.test"), "Initial guide")
        .await
        .unwrap();
    assert!(matches!(
        public.article("en", "first-guide").await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        repo.transition_with_reason(c, id, 1, Action::Publish, "Review wiki change")
            .await,
        Err(Error::Conflict)
    ));
    repo.transition_with_reason(c, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(c, id, 2, Action::Publish, "Review wiki change")
        .await
        .unwrap();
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
    repo.transition_with_reason(c, id, 3, Action::Unpublish, "Review wiki change")
        .await
        .unwrap();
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
    repo.transition_with_reason(c, id, 5, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.restore(c, id, 6, 1, "Review wiki change")
        .await
        .unwrap();
    let (guide, values) = repo.get(c, id).await.unwrap();
    assert_eq!(guide.status, "draft");
    assert_eq!(values[0].markdown, input()[0].markdown);
    assert!(matches!(
        repo.transition_with_reason(c, id, 7, Action::Publish, "Review wiki change")
            .await,
        Err(Error::Conflict)
    ));
    assert_eq!(repo.history(c, id, None).await.unwrap().len(), 6);
    repo.transition_with_reason(c, id, 7, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(c, id, 8, Action::Publish, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(c, id, 9, Action::Archive, "Review wiki change")
        .await
        .unwrap();
    assert!(matches!(
        public.article("pl", "first-guide").await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        repo.transition_with_reason(c, id, 10, Action::Submit, "Review wiki change")
            .await,
        Err(Error::Conflict)
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE target=$1")
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 10);
    assert!(matches!(
        repo.restore(c, id, 10, 1, " ").await,
        Err(Error::Invalid)
    ));
    repo.restore(c, id, 10, 1, "Reopen archived guide")
        .await
        .unwrap();
    let (guide, values) = repo.get(c, id).await.unwrap();
    assert_eq!((guide.status.as_str(), guide.version), ("draft", 11));
    assert_eq!(values[0].markdown, input()[0].markdown);
    let audited: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE target=$1 AND action='wiki.restored'
         AND before->>'status'='archived' AND after->>'status'='draft'
         AND after->>'reason'='Reopen archived guide')",
    )
    .bind(id.to_string())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(audited);

    db.close().await;
}
#[tokio::test]
async fn database_restore_recovers_entity_binding_and_requires_historical_confirmation() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let repo = db.repo();
    let context = db.context();
    let original = input();
    let id = repo.create(context, &original, None, "").await.unwrap();
    let mut edited = original.clone();
    edited[0].markdown = "Edited guide".into();
    repo.edit_with_entity(context, id, 1, &edited, "", Some("items:100"))
        .await
        .unwrap();
    let app = db.app();
    let (cookie, token) = editor_session(&app).await;
    let restore = |version| format!("/admin/wiki/articles/{id}/revisions/{version}/restore");
    assert_eq!(
        post(
            app.clone(),
            &restore(1),
            &cookie,
            &token,
            "lock_version=2&reason=Review+wiki+change"
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let (guide, restored) = repo.get(context, id).await.unwrap();
    assert_eq!(guide.entity_key, None);
    assert_eq!(restored[1].markdown, original[0].markdown);

    // A pre-migration insert carries no evidence of the historical binding.
    sqlx::query(
        "INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
         SELECT uuidv7(),guide_id,99,locale,title,slug,summary,'Historical guide',editor,change_note
         FROM wiki_revisions WHERE guide_id=$1 AND version=1",
    )
    .bind(id)
    .execute(&db.pool)
    .await
    .unwrap();
    let too_long = "x".repeat(526);
    for form in [
        "lock_version=3&reason=Review+wiki+change&historical_entity_key=items%3A100",
        "lock_version=3&reason=Review+wiki+change&confirm_binding=true",
        &format!(
            "lock_version=3&reason=Review+wiki+change&confirm_binding=true&historical_entity_key={too_long}"
        ),
    ] {
        assert_eq!(
            post(app.clone(), &restore(99), &cookie, &token, form)
                .await
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let (guide, _) = repo.get(context, id).await.unwrap();
    assert_eq!((guide.version, guide.entity_key), (3, None));
    assert_eq!(
        post(
            app.clone(),
            &restore(99),
            &cookie,
            &token,
            "lock_version=3&reason=Review+wiki+change&confirm_binding=true&historical_entity_key=items%3A100",
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let (guide, restored) = repo.get(context, id).await.unwrap();
    assert_eq!(guide.entity_key.as_deref(), Some("items:100"));
    assert_eq!(restored[1].markdown, "Historical guide");
    assert_eq!(
        post(
            app,
            &restore(2),
            &cookie,
            &token,
            "lock_version=4&reason=Review+wiki+change&confirm_binding=true&historical_entity_key=",
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    let (guide, restored) = repo.get(context, id).await.unwrap();
    assert_eq!(guide.entity_key.as_deref(), Some("items:100"));
    assert_eq!(restored[1].markdown, edited[0].markdown);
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
    repo.transition_with_reason(c, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    assert!(matches!(
        repo.transition_with_reason(c, id, 2, Action::Publish, "Review wiki change")
            .await,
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
    assert!(
        repo.restore(c, id, 3, 999, "Review wiki change")
            .await
            .is_err()
    );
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
    repo.transition_with_reason(c, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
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
    let publish_error = repo
        .transition_with_reason(c, id, 2, Action::Publish, "Review wiki change")
        .await
        .expect_err("the audit trigger must reject publication");
    assert!(
        matches!(&publish_error, Error::Authorization(RbacError::Storage(sqlx::Error::Database(error)))
            if error.message() == "audit unavailable"),
        "unexpected publication error: {publish_error:?}"
    );
    assert_eq!(repo.get(c, id).await.unwrap().0.status, "in_review");
    let edit_error = repo
        .edit(c, id, 2, &input(), "Clarify the guide during review")
        .await
        .expect_err("the audit trigger must reject the edit");
    assert!(
        matches!(&edit_error, Error::Authorization(RbacError::Storage(sqlx::Error::Database(error)))
            if error.message() == "audit unavailable"),
        "unexpected edit error: {edit_error:?}"
    );
    let revision_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wiki_revisions WHERE guide_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        revision_rows, 2,
        "the edit must roll back its revision rows"
    );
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
                &format!("lock_version={version}&reason=Review+wiki+change")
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
        StatusCode::BAD_REQUEST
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
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(
            app.clone(),
            &format!("/admin/wiki/articles/{id}/unpublish"),
            &cookie,
            token,
            "lock_version=1&reason=Review+wiki+change"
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
async fn database_public_search_locale_pagination_and_throttling() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let c = db.context();
    let id = repo.create(c, &input(), None, "").await.unwrap();
    repo.transition_with_reason(c, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(c, id, 2, Action::Publish, "Review wiki change")
        .await
        .unwrap();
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
async fn postgres_wiki_article_varies_on_saved_language() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let repo = db.repo();
    let actor = db.context();
    let mut translations = input();
    translations[0].slug = "pierwsze-kroki".into();
    let id = repo.create(actor, &translations, None, "").await.unwrap();
    repo.transition_with_reason(actor, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(actor, id, 2, Action::Publish, "Review wiki change")
        .await
        .unwrap();

    let app = crate::entities::mount(
        db.app(),
        crate::entities::EntityState::new(db.pool.clone(), false),
    );
    let path = "/wiki/articles/pierwsze-kroki";
    let polish = get_with_saved_language(&app, path, "pl").await;
    let english = get_with_saved_language(&app, path, "en").await;
    let missing = get_with_saved_language(&app, "/wiki/articles/missing", "en").await;
    let wrong_edition =
        get_with_saved_language(&app, "/en/wiki/articles/pierwsze-kroki", "en").await;
    db.close().await;
    assert_eq!(polish.status(), StatusCode::OK);
    assert_eq!(english.status(), StatusCode::OK);
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(wrong_edition.status(), StatusCode::NOT_FOUND);
    for (response, lang, title) in [(polish, "pl", "Guide pl"), (english, "en", "Guide en")] {
        assert_eq!(response.headers()[header::VARY], "Accept-Language, Cookie");
        let html = body(response).await;
        assert!(html.contains(&format!(r#"<html lang="{lang}""#)));
        assert!(html.contains(&format!("<h1>{title}</h1>")));
    }
    assert_eq!(missing.headers()[header::VARY], "Accept-Language, Cookie");
    assert!(body(missing).await.contains(r#"<html lang="en""#));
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
            alternate: "/admin/wiki/articles/123/revisions?lang=en",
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
                entity_binding: Some(String::new()),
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
        let before = uri.split_once('?').and_then(|(_, query)| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "before")
                .map(|(_, version)| version.parse::<i64>().unwrap())
        });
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
                _ => repo.restore(context, id, 1, 1, "Review wiki change").await,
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
                repo.restore(context, id, 2, 1, "Review wiki change").await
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
    for page in ["edit", "preview/pl", "preview/en"] {
        let response = get(db.app(), &format!("/admin/wiki/articles/{id}/{page}")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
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
        Err(Error::InvalidBinding)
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
    let bind = format!("{form}&lock_version=1&reason=Review+wiki+change&entity_key={binding}");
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

    for malformed in ["item:100", "items:", "items:%00", &"x".repeat(257)] {
        let invalid =
            format!("{form}&lock_version=2&reason=Review+wiki+change&entity_key={malformed}");
        let response = post(app.clone(), &path, &cookie, token, &invalid).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(response).await;
        assert!(html.contains("items:100"));
        assert!(html.contains(r#"aria-invalid="true""#));
        assert!(html.contains(r#"value="Poradnik""#));
    }
    let guide = repo.get(context, id).await.unwrap().0;
    assert_eq!(guide.version, 2);
    assert_eq!(guide.entity_key.as_deref(), Some(binding));

    let clear = format!("{form}&lock_version=2&reason=Review+wiki+change&entity_key=");
    assert_eq!(
        post(app, &path, &cookie, token, &clear).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(repo.get(context, id).await.unwrap().0.entity_key, None);

    sqlx::query("UPDATE wiki_guides SET entity_key='item:100' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await
        .unwrap();
    repo.transition_with_reason(context, id, 3, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    assert!(matches!(
        repo.transition_with_reason(context, id, 4, Action::Publish, "Review wiki change")
            .await,
        Err(Error::InvalidBinding)
    ));
    let (guide, _) = repo.get(context, id).await.unwrap();
    assert_eq!((guide.status.as_str(), guide.version), ("in_review", 4));
    db.close().await;
}

#[tokio::test]
async fn game_evidence_status_uses_the_wiki_staff_guard() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let mut db = Database::open().await.expect("disposable PostgreSQL");
    let path = "/admin/wiki/game-evidence";
    let app = db.app();
    let response = get(app.clone(), path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let html = body(response).await;
    assert!(html.contains("Game evidence status"));
    for public in ["/en/wiki", "/pl/wiki"] {
        assert!(!html.contains(&format!(r#"href="{public}""#)));
    }

    for (lang, other, title) in [
        ("en", "pl", "Game evidence status"),
        ("pl", "en", "Stan danych z gry"),
    ] {
        let home = format!("/admin/wiki/articles?lang={lang}");
        let evidence = format!("{path}?lang={lang}");
        let alternate = format!("{path}?lang={other}");
        let response = get(app.clone(), &evidence).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .extensions()
                .get::<oteryn_web::chrome::AlternateUrl>()
                .map(|url| url.0.as_str()),
            Some(alternate.as_str())
        );
        let html = body(response).await;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(html.contains(&format!("<h1>{title}</h1>")));
        assert!(html.contains(&format!(r#"href="{alternate}" lang="{other}""#)));
        assert!(html.contains(&format!(r#"href="{home}">Oteryn Wiki</a>"#)));
        assert!(html.contains(&format!(r#"href="/admin/wiki?lang={lang}""#)));
        for public in ["/en/wiki", "/pl/wiki"] {
            assert!(!html.contains(&format!(r#"href="{public}""#)));
        }

        for list in [home, format!("/admin/wiki?lang={lang}")] {
            let listed = get(app.clone(), &list).await;
            assert_eq!(listed.status(), StatusCode::OK);
            assert!(
                body(listed)
                    .await
                    .contains(&format!(r#"href="{evidence}""#))
            );
        }
    }

    let invalid = get(app, &format!("{path}?lang=https%3A%2F%2Fexample.invalid")).await;
    assert_eq!(invalid.status(), StatusCode::OK);
    let html = body(invalid).await;
    assert!(html.contains(r#"<html lang="en">"#));
    assert!(html.contains(&format!(r#"href="{path}?lang=pl""#)));
    assert!(!html.contains("example.invalid"));

    let disabled = public_router(db.pool.clone()).merge(staff_router(
        db.pool.clone(),
        PanelConfig {
            admin_panel: false,
            host: "staff.test".into(),
        },
        db.identity.clone(),
        db.identity.clone(),
    ));
    for lang in ["en", "pl"] {
        for admin in ["/admin/wiki", "/admin/wiki/articles", path] {
            let response = get(disabled.clone(), &format!("{admin}?lang={lang}")).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert!(!body(response).await.contains(path));
        }
        let public = get(disabled.clone(), &format!("/{lang}/wiki")).await;
        assert_eq!(public.status(), StatusCode::OK);
        let html = body(public).await;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(!html.contains(path));
    }

    db.identity.actor = Uuid::now_v7();
    for lang in ["en", "pl"] {
        let response = get(db.app(), &format!("{path}?lang={lang}")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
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
        for (can_publish, app) in [(true, &publisher), (false, &editor)] {
            let edit = format!("/admin/wiki/articles/{id}/edit");
            let response = get(app.clone(), &edit).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await;
            assert_eq!(
                html.contains(&format!(
                    "action=\"/admin/wiki/articles/{id}/publish?lang=en\""
                )),
                can_publish && index == 1
            );
            assert_eq!(
                html.contains(&format!(
                    "action=\"/admin/wiki/articles/{id}/unpublish?lang=en\""
                )),
                can_publish && index == 2
            );
            assert_eq!(
                html.contains(&format!(
                    "action=\"/admin/wiki/articles/{id}/archive?lang=en\""
                )),
                can_publish && index < 3
            );
            let response = get(app.clone(), &path).await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = body(response).await;
            assert!(html.contains("Guide en"));
            let offers_restore = html.contains(&format!("{path}/1/restore"));
            assert_eq!(
                html.contains(r#"name="reason" maxlength="500" required"#),
                offers_restore
            );
            visible.push(offers_restore);
        }
        visibility.push(visible);
        if let Some(action) = action {
            repo.transition_with_reason(
                context,
                id,
                index as i64 + 1,
                action,
                "Review wiki change",
            )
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
            vec![true, false],
        ]
    );
}

#[tokio::test]
async fn staff_wiki_language_switches_keep_the_staff_page() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let id = db
        .repo()
        .create(db.context(), &input(), None, "")
        .await
        .unwrap();
    let app = db.app();
    for path in [
        "/admin/wiki/articles".to_owned(),
        format!("/admin/wiki/articles/{id}/edit"),
        format!("/admin/wiki/articles/{id}/revisions"),
    ] {
        let from = format!("{path}?lang=en");
        let to = format!("{path}?lang=pl");
        let response = get(app.clone(), &from).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .extensions()
                .get::<oteryn_web::chrome::AlternateUrl>()
                .unwrap()
                .0,
            to
        );
        assert!(body(response).await.contains(&format!("href=\"{to}\"")));
        let response = get(app.clone(), &to).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        assert!(html.contains(r#"<html lang="pl">"#));
        assert!(html.contains(&format!("href=\"{from}\"")));
    }
    let en = format!("/admin/wiki/articles/{id}/preview/en");
    let pl = format!("/admin/wiki/articles/{id}/preview/pl");
    for (from, to, lang) in [(&en, &pl, "en"), (&pl, &en, "pl")] {
        let response = get(app.clone(), from).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &response
                .extensions()
                .get::<oteryn_web::chrome::AlternateUrl>()
                .unwrap()
                .0,
            to
        );
        let html = body(response).await;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(html.contains(&format!("href=\"{to}\"")));
    }
    db.close().await;
}

#[tokio::test]
async fn staff_locale_falls_back_for_unsupported_query_values() {
    let (mut parts, _) = Request::get("/admin/wiki?lang=%3Cscript%3E&before=42")
        .header(header::ACCEPT_LANGUAGE, "pl")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    let locale = StaffLocale::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    assert_eq!(locale.lang, "pl");
    assert!(!locale.explicit);
    assert_eq!(locale.alternate, "/admin/wiki?lang=en&before=42");
}

#[tokio::test]
async fn staff_wiki_selected_language_survives_pagination_and_panel_links() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let id = db
        .repo()
        .create(db.context(), &input(), None, "")
        .await
        .unwrap();
    for version in 1..=HISTORY_PAGE_VERSIONS {
        db.repo()
            .edit(db.context(), id, version, &input(), "")
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO wiki_guides(id) SELECT uuidv7() FROM generate_series(1,100)")
        .execute(&db.pool)
        .await
        .unwrap();
    let article = format!("{ARTICLES}/{id}");
    for (lang, browser) in [("pl", "en"), ("en", "pl")] {
        let app = staff_browser(&db, browser);
        let html = localized_staff_page(&app, &format!("/admin/wiki?lang={lang}"), lang).await;
        let next = next_staff_link(&html);
        let next_url = format!("/admin/wiki{next}");
        let older = localized_staff_page(&app, &next_url, lang).await;
        assert!(older.contains("/edit?lang="));
        assert!(!older.contains(r#"rel="next""#));
        let error = get(
            app.clone(),
            &format!("{ARTICLES}?lang={lang}&before=invalid"),
        )
        .await;
        assert_staff_error(error, StatusCode::BAD_REQUEST, lang).await;

        let panel = html_attribute(&html, "href", "/admin/wiki/game-evidence");
        let panel = localized_staff_page(&app, panel, lang).await;
        let back = html_attribute(&panel, "href", "/admin/wiki");
        localized_staff_page(&app, back, lang).await;

        let editor = localized_staff_page(&app, &format!("{article}/edit?lang={lang}"), lang).await;
        let preview = html_attribute(&editor, "href", &format!("{article}/preview/{browser}"));
        let preview = localized_staff_page(&app, preview, lang).await;
        assert!(preview.contains(&format!("Guide {browser}")));
        let home = html_attribute(&preview, "href", ARTICLES);
        localized_staff_page(&app, home, lang).await;

        let history = format!("{article}/revisions");
        let html = localized_staff_page(&app, &format!("{history}?lang={lang}"), lang).await;
        let older = next_staff_link(&html);
        let response = get(app.clone(), &older).await;
        assert_eq!(response.status(), StatusCode::OK);
        let alternate = &response
            .extensions()
            .get::<oteryn_web::chrome::AlternateUrl>()
            .unwrap()
            .0;
        assert_eq!(alternate, &format!("{history}?lang={browser}&before=2"));
        let html = body(response).await;
        assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(html.contains("Guide en (en) · 1"));
        let latest = html_attribute(&html, "href", &format!("{history}?lang={lang}"));
        let latest = localized_staff_page(&app, latest, lang).await;
        assert!(latest.contains(r#"rel="next""#));
        let error = get(app, &format!("{history}?lang={lang}&before=invalid")).await;
        assert_staff_error(error, StatusCode::BAD_REQUEST, lang).await;
    }
    let disabled = public_router(db.pool.clone()).merge(staff_router(
        db.pool.clone(),
        PanelConfig {
            admin_panel: false,
            host: "staff.test".into(),
        },
        db.identity.clone(),
        db.identity.clone(),
    ));
    for lang in ["pl", "en"] {
        let response = get(disabled.clone(), &format!("/admin/wiki?lang={lang}")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!body(response).await.contains("href=\"/admin/wiki"));
        let public = localized_staff_page(&disabled, &format!("/{lang}/wiki"), lang).await;
        assert!(!public.contains("href=\"/admin/wiki"));
    }
    db.close().await;
}

fn staff_browser(db: &Database, browser: &'static str) -> Router {
    db.app().layer(middleware::from_fn(
        move |mut request: Request<Body>, next: Next| async move {
            request.headers_mut().insert(
                header::ACCEPT_LANGUAGE,
                axum::http::HeaderValue::from_static(browser),
            );
            next.run(request).await
        },
    ))
}

fn next_staff_link(html: &str) -> String {
    html.split_once(r#"rel="next" href=""#)
        .expect("next link")
        .1
        .split_once('"')
        .unwrap()
        .0
        .replace("&amp;", "&")
        .replace("&#38;", "&")
}

async fn assert_staff_error(response: Response, status: StatusCode, lang: &str) {
    assert_eq!(response.status(), status);
    let html = body(response).await;
    assert!(html.contains(&format!(r#"<html lang="{lang}">"#)));
    assert!(html.contains(&format!(r#"href="{ARTICLES}?lang={lang}""#)));
}

fn html_attribute<'a>(html: &'a str, attribute: &str, prefix: &str) -> &'a str {
    html.split(&format!(r#"{attribute}=""#))
        .skip(1)
        .filter_map(|tail| tail.split_once('"').map(|(value, _)| value))
        .find(|value| {
            value
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('?'))
        })
        .unwrap_or_else(|| panic!("missing {attribute} for {prefix}"))
}

async fn localized_staff_page(app: &Router, path: &str, lang: &str) -> String {
    let response = get(app.clone(), path).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let html = body(response).await;
    assert!(html.contains(&format!(r#"<html lang="{lang}">"#)), "{path}");
    html
}

#[tokio::test]
async fn staff_wiki_selected_language_survives_browser_mutations() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    for (lang, browser) in [("pl", "en"), ("en", "pl")] {
        let app = staff_browser(&db, browser);
        let listing = localized_staff_page(&app, ARTICLES, browser).await;
        let switch = format!("{ARTICLES}?lang={lang}");
        assert!(listing.contains(&format!(r#"href="{switch}" lang="{lang}""#)));
        let listing = localized_staff_page(&app, &switch, lang).await;
        let create = html_attribute(&listing, "href", "/admin/wiki/articles/create");
        let response = get(app.clone(), create).await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let session_cookie = axum::http::HeaderValue::from_str(&cookie).unwrap();
        let app = app.layer(middleware::from_fn(
            move |mut request: Request<Body>, next: Next| {
                if request.method() == Method::GET {
                    request
                        .headers_mut()
                        .insert(header::COOKIE, session_cookie.clone());
                }
                next.run(request)
            },
        ));
        let html = body(response).await;
        assert!(
            html.contains(&format!(r#"<html lang="{lang}">"#)),
            "{create}"
        );
        let token = html
            .split_once(r#"name="_csrf" value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let create_action = html_attribute(&html, "action", ARTICLES);
        let form = format!(
            "pl_title=Poradnik&pl_slug=poradnik-{lang}&pl_summary=Opis&pl_markdown=Original&en_title=Guide&en_slug=guide-{lang}&en_summary=Summary&en_markdown=Original"
        );
        let submit = |path: &str, csrf: &str, fields: &str| {
            let app = app.clone();
            let path = path.to_owned();
            let cookie = cookie.clone();
            let payload = format!("_csrf={csrf}&{fields}");
            async move { submit_editor_form(&app, &path, &cookie, payload).await }
        };
        assert_eq!(
            submit(create_action, "wrong", &form).await.status(),
            StatusCode::FORBIDDEN
        );
        let response = submit(create_action, token, "lock_version=bad").await;
        assert_staff_error(response, StatusCode::UNPROCESSABLE_ENTITY, lang).await;

        let created = submit(create_action, token, &form).await;
        assert_eq!(created.status(), StatusCode::SEE_OTHER);
        let edit_url = created.headers()[header::LOCATION].to_str().unwrap();
        let id: Uuid = edit_url.split('/').nth(4).unwrap().parse().unwrap();
        let article = format!("{ARTICLES}/{id}");
        assert_eq!(edit_url, format!("{article}/edit?lang={lang}"));
        let listing = localized_staff_page(&app, &switch, lang).await;
        assert_eq!(
            html_attribute(&listing, "href", &format!("{article}/edit")),
            edit_url
        );
        let editor = localized_staff_page(&app, edit_url, lang).await;
        assert_eq!(html_attribute(&editor, "value", token), token);
        let edit_action = html_attribute(&editor, "action", &article);
        let update = form.replace("Original", "Updated");
        let invalid_binding = format!("{update}&lock_version=1&entity_key=creature:rat");
        let response = submit(edit_action, token, &invalid_binding).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let rejected = body(response).await;
        assert!(rejected.contains(&format!(r#"<html lang="{lang}">"#)));
        assert!(rejected.contains(r#"aria-invalid="true""#));
        assert_eq!(html_attribute(&rejected, "action", &article), edit_action);
        assert_eq!(db.repo().get(db.context(), id).await.unwrap().0.version, 1);

        let saved = submit(edit_action, token, &format!("{update}&lock_version=1")).await;
        assert_eq!(saved.status(), StatusCode::SEE_OTHER);
        assert_eq!(saved.headers()[header::LOCATION], edit_url);
        let editor = localized_staff_page(&app, edit_url, lang).await;
        assert!(editor.contains(">Updated</textarea>"));
        for (action, version) in [("submit-review", 2), ("return-draft", 3)] {
            let editor = localized_staff_page(&app, edit_url, lang).await;
            let transition = html_attribute(&editor, "action", &format!("{article}/{action}"));
            let response = submit(transition, token, "lock_version=bad").await;
            assert_staff_error(response, StatusCode::UNPROCESSABLE_ENTITY, lang).await;
            let response = submit(
                transition,
                token,
                &format!("lock_version={version}&reason=Review+wiki+change"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(response.headers()[header::LOCATION], edit_url);
        }

        let history = html_attribute(&editor, "href", &format!("{article}/revisions"));
        let history = localized_staff_page(&app, history, lang).await;
        assert_eq!(html_attribute(&history, "value", token), token);
        let restore = html_attribute(
            &history,
            "action",
            &format!("{article}/revisions/1/restore"),
        );
        let response = submit(restore, token, "lock_version=bad").await;
        assert_staff_error(response, StatusCode::UNPROCESSABLE_ENTITY, lang).await;
        let response = submit(restore, "wrong", "lock_version=4").await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let restore_form = "lock_version=4&reason=Review+wiki+change";
        let response = submit(restore, token, restore_form).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], edit_url);
        let editor = localized_staff_page(&app, edit_url, lang).await;
        assert!(editor.contains(">Original</textarea>"));

        let replay = submit(restore, token, restore_form).await;
        assert_staff_error(replay, StatusCode::CONFLICT, lang).await;
        let (guide, values) = db.repo().get(db.context(), id).await.unwrap();
        assert_eq!((guide.version, guide.status.as_str()), (5, "draft"));
        assert_eq!(values.len(), 2);
        assert!(values.iter().all(|value| value.markdown == "Original"));
        let restores: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='wiki.restored' AND target=$1",
        )
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(restores, 1);
    }
    db.close().await;
}

#[tokio::test]
async fn staff_browser_saves_single_language_drafts_but_refuses_publication() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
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
    assert!(!html.contains(" required"));
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let base = "pl_title=Poradnik&pl_slug=poradnik&pl_summary=Opis&pl_markdown=Treść";
    let incomplete = format!("{base}&en_title=Incomplete&en_slug=&en_summary=&en_markdown=");
    assert_eq!(
        post(app.clone(), ARTICLES, &cookie, token, &incomplete)
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    let form = format!("{base}&en_title=&en_slug=&en_summary=&en_markdown=");
    let created = post(app.clone(), ARTICLES, &cookie, token, &form).await;
    assert_eq!(created.status(), StatusCode::SEE_OTHER);
    let edit = created.headers()[header::LOCATION].to_str().unwrap();
    let path = edit
        .split_once('?')
        .unwrap()
        .0
        .strip_suffix("/edit")
        .unwrap();
    let updated = post(
        app.clone(),
        path,
        &cookie,
        token,
        &format!("{form}&lock_version=1&reason=Review+wiki+change"),
    )
    .await;
    assert_eq!(updated.status(), StatusCode::SEE_OTHER);
    let submitted = post(
        app.clone(),
        &format!("{path}/submit-review"),
        &cookie,
        token,
        "lock_version=2&reason=Review+wiki+change",
    )
    .await;
    assert_eq!(submitted.status(), StatusCode::SEE_OTHER);
    let refused = post(
        app,
        &format!("{path}/publish"),
        &cookie,
        token,
        "lock_version=3&reason=Review+wiki+change",
    )
    .await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let id = path.rsplit('/').next().unwrap().parse().unwrap();
    let (guide, values) = db.repo().get(db.context(), id).await.unwrap();
    assert_eq!(guide.status, "in_review");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0].locale, "pl");
    db.close().await;
}

#[tokio::test]
async fn staff_editor_previews_only_saved_translations() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let app = db.app();
    let disabled = public_router(db.pool.clone()).merge(staff_router(
        db.pool.clone(),
        PanelConfig {
            admin_panel: false,
            host: "staff.test".into(),
        },
        db.identity.clone(),
        db.identity.clone(),
    ));
    let (cookie, token) = editor_session(&app).await;
    for (saved, missing) in [("pl", "en"), ("en", "pl")] {
        let form = format!(
            "_csrf={token}&{saved}_title=Saved+{saved}&{saved}_slug=preview-{saved}&{saved}_summary=Summary&{saved}_markdown=Saved+body"
        );
        let created = submit_editor_form(&app, ARTICLES, &cookie, form.clone()).await;
        assert_eq!(created.status(), StatusCode::SEE_OTHER);
        let location = created.headers()[header::LOCATION].to_str().unwrap();
        // The redirect keeps the request's staff language (English by default).
        let edit = location.strip_suffix("?lang=en").unwrap();
        let path = edit.strip_suffix("/edit").unwrap();
        let id = path.rsplit('/').next().unwrap().parse().unwrap();
        let saved_preview = format!("{path}/preview/{saved}");
        let missing_preview = format!("{path}/preview/{missing}");
        // Preview links carry the staff language; any link to the missing
        // edition counts as offering it.
        let saved_link = format!(r#"href="{saved_preview}?lang="#);
        let missing_link = format!(r#"href="{missing_preview}"#);

        for listing in ["/admin/wiki", ARTICLES] {
            let html = body(get(app.clone(), listing).await).await;
            assert!(html.contains(&format!(r#"href="{location}""#)));
            assert!(!html.contains("/preview/"));
            assert_eq!(
                get(disabled.clone(), listing).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        let editor = get(app.clone(), &format!("{edit}?lang={saved}")).await;
        assert_eq!(editor.status(), StatusCode::OK);
        let html = body(editor).await;
        assert!(html.contains(&saved_link));
        assert!(!html.contains(&missing_link), "offered {missing_preview}");
        assert!(html.contains(&format!(r#"name="{missing}_title""#)));
        let preview = get(app.clone(), &saved_preview).await;
        assert_eq!(preview.status(), StatusCode::OK);
        let html = body(preview).await;
        assert!(html.contains("Saved body"));
        assert!(html.contains(&format!(r#"href="{edit}?lang={missing}""#)));
        assert!(!html.contains(&missing_link));
        for route in [missing_preview.as_str(), &format!("{path}/preview/fr")] {
            assert_eq!(
                get(app.clone(), route).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        for route in [edit, saved_preview.as_str(), missing_preview.as_str()] {
            assert_eq!(
                get(disabled.clone(), route).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        let public = get(disabled.clone(), &format!("/{saved}/wiki")).await;
        assert_eq!(public.status(), StatusCode::OK);
        assert!(!body(public).await.contains("/admin/wiki"));

        let second = format!(
            "{missing}_title=New+translation&{missing}_slug=second-{saved}&{missing}_summary=Summary&{missing}_markdown=New+body"
        );
        let invalid = format!("_csrf={token}&{second}&entity_key=invalid&lock_version=1");
        let rejected = submit_editor_form(&app, path, &cookie, invalid).await;
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = body(rejected).await;
        assert!(html.contains("New translation"));
        assert!(html.contains(&saved_link));
        assert!(!html.contains(&missing_link));

        let bilingual = format!("{form}&{second}&lock_version=1");
        let updated = submit_editor_form(&app, path, &cookie, bilingual).await;
        assert_eq!(updated.status(), StatusCode::SEE_OTHER);
        let html = body(get(app.clone(), edit).await).await;
        assert!(html.contains(&saved_link));
        assert!(html.contains(&missing_link));
        let preview = get(app.clone(), &missing_preview).await;
        assert_eq!(preview.status(), StatusCode::OK);
        assert!(body(preview).await.contains("New body"));

        let history = format!("{path}/revisions");
        let restore = format!("{history}/1/restore");
        let html = body(get(app.clone(), &history).await).await;
        assert!(html.contains(&format!(r#"action="{restore}?lang=en""#)));
        assert!(!html.contains("/preview/"));
        for status in [StatusCode::SEE_OTHER, StatusCode::CONFLICT] {
            let response = post(
                app.clone(),
                &restore,
                &cookie,
                &token,
                "lock_version=2&reason=Review+wiki+change",
            )
            .await;
            assert_eq!(response.status(), status);
        }
        let (guide, translations) = db.repo().get(db.context(), id).await.unwrap();
        assert_eq!(guide.version, 3);
        assert_eq!(translations.len(), 1);
        assert_eq!(translations[0].locale, saved);
        let fresh_app = db.app();
        let html = body(get(fresh_app.clone(), edit).await).await;
        assert!(html.contains(&saved_link));
        assert!(!html.contains(&missing_link));
        assert_eq!(
            get(fresh_app, &missing_preview).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    db.close().await;
}

#[tokio::test]
async fn restore_recovers_recorded_binding_and_requires_historical_choice() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let repo = db.repo();
    let context = db.context();
    let source = input();
    let id = repo
        .create(context, &source, Some("creatures:dragon"), "")
        .await
        .unwrap();
    let mut replacement = source.clone();
    for value in &mut replacement {
        value.markdown = "A rat.".into();
    }
    repo.edit_with_entity(context, id, 1, &replacement, "", Some("creatures:rat"))
        .await
        .unwrap();
    let old_version = 2;
    let recorded = repo.get(context, id).await.unwrap().0;
    assert_eq!(recorded.entity_key.as_deref(), Some("creatures:rat"));
    repo.restore_with_binding(
        context,
        id,
        old_version,
        1,
        Some("creatures:rat"),
        "Review wiki change",
    )
    .await
    .unwrap();
    let (restored, translations) = repo.get(context, id).await.unwrap();
    assert_eq!(restored.entity_key.as_deref(), Some("creatures:dragon"));
    assert_eq!(translations[0].markdown, source[0].markdown);
    assert_eq!((restored.version, restored.status.as_str()), (3, "draft"));

    // Simulate a revision written before the migration. The current guide
    // binding cannot establish which entity this historical article described.
    sqlx::query(
        "INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note)
         VALUES(uuidv7(),$1,99,'en','Historical guide','old-guide','Summary','Old prose',$2,'')",
    ).bind(id).bind(context.account).execute(&db.pool).await.unwrap();
    let path = format!("/admin/wiki/articles/{id}/revisions/99/restore");
    let app = db.app();
    let response = get(
        app.clone(),
        &format!("/admin/wiki/articles/{id}/revisions?lang=pl"),
    )
    .await;
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let html = body(response).await;
    assert!(html.contains("name=\"confirm_binding\""));
    let action = html_attribute(&html, "action", &path);
    assert_eq!(action, format!("{path}?lang=pl"));
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    for form in [
        "lock_version=3&reason=Review+wiki+change",
        "lock_version=3&reason=Review+wiki+change&confirm_binding=true&historical_entity_key=creature:rat",
    ] {
        let response = post(app.clone(), action, &cookie, token, form).await;
        assert_staff_error(response, StatusCode::UNPROCESSABLE_ENTITY, "pl").await;
        assert_eq!(repo.get(context, id).await.unwrap().0.version, 3);
    }
    let response = post(
        app,
        action,
        &cookie,
        token,
        "lock_version=3&reason=Review+wiki+change&confirm_binding=true&historical_entity_key=",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("{ARTICLES}/{id}/edit?lang=pl")
    );
    let (restored, values) = repo.get(context, id).await.unwrap();
    assert_eq!(restored.entity_key, None);
    assert_eq!(values[0].markdown, "Old prose");
    repo.edit_with_entity(context, id, 4, &values, "", Some("creatures:rat"))
        .await
        .unwrap();
    repo.restore(context, id, 5, 4, "Review wiki change")
        .await
        .unwrap();
    assert_eq!(repo.get(context, id).await.unwrap().0.entity_key, None);
    db.close().await;
}

#[tokio::test]
async fn postgres_legacy_article_alias_resolves_published_slug() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let mut articles = input();
    articles[0].slug = "pierwsze-kroki".into();
    articles[1].slug = "getting-started".into();
    let repo = db.repo();
    let actor = db.context();
    let id = repo.create(actor, &articles, None, "Guide").await.unwrap();
    let app = public_router(db.pool.clone()).fallback(oteryn_web::redirects::redirect);
    assert_eq!(
        get(app.clone(), "/wiki/getting-started").await.status(),
        StatusCode::NOT_FOUND,
    );
    repo.transition_with_reason(actor, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(actor, id, 2, Action::Publish, "Review wiki change")
        .await
        .unwrap();
    for (saved, slug, target) in [
        ("pl", "getting-started", "/en/wiki/articles/getting-started"),
        ("en", "pierwsze-kroki", "/pl/wiki/articles/pierwsze-kroki"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/wiki/{slug}?page=2&secret=hidden"))
                    .header(header::COOKIE, format!("portal_language={saved}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        assert_eq!(location, format!("{target}?page=2"));
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(get(app.clone(), location).await.status(), StatusCode::OK);
    }
    repo.transition_with_reason(actor, id, 3, Action::Unpublish, "Review wiki change")
        .await
        .unwrap();
    for slug in ["pierwsze-kroki", "getting-started"] {
        let response = get(app.clone(), &format!("/wiki/{slug}")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!response.headers().contains_key(header::LOCATION));
    }
    db.close().await;
}

#[tokio::test]
async fn wiki_article_footer_follows_published_translation_slug() {
    use oteryn_web::chrome::{Shell, middleware};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let mut articles = input();
    articles[0].slug = "pierwsze-kroki".into();
    articles[1].slug = "getting-started".into();
    let repo = db.repo();
    let actor = db.context();
    let id = repo.create(actor, &articles, None, "Guide").await.unwrap();
    let app = public_router(db.pool.clone()).layer(axum::middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
        },
        middleware,
    ));
    let en = "/en/wiki/articles/getting-started";
    let pl = "/pl/wiki/articles/pierwsze-kroki";
    assert_eq!(get(app.clone(), en).await.status(), StatusCode::NOT_FOUND);
    repo.transition_with_reason(actor, id, 1, Action::Submit, "Review wiki change")
        .await
        .unwrap();
    repo.transition_with_reason(actor, id, 2, Action::Publish, "Review wiki change")
        .await
        .unwrap();
    for (saved, browser, slug) in [
        ("en", "pl", "getting-started"),
        ("pl", "en", "pierwsze-kroki"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/wiki/articles/{slug}"))
                    .header(header::COOKIE, format!("portal_language={saved}"))
                    .header(header::ACCEPT_LANGUAGE, browser)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], saved);
        let html = body(response).await;
        assert!(html.contains(&format!(r#"<html lang="{saved}""#)));
        assert!(html.contains(&format!(
            r#"<link rel="canonical" href="/{saved}/wiki/articles/{slug}">"#
        )));
    }
    for (alias, canonical) in [
        ("/wiki", "/pl/wiki"),
        (
            "/wiki/search?q=Guide&page=2",
            "/pl/wiki/search?q=Guide&#38;page=2",
        ),
    ] {
        for path in [alias.to_owned(), format!("/pl{alias}")] {
            let response = get(app.clone(), &path).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                body(response)
                    .await
                    .contains(&format!(r#"<link rel="canonical" href="{canonical}">"#))
            );
        }
    }
    let legacy = |path| {
        Request::get(path)
            .header(header::COOKIE, "portal_language=pl")
            .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .body(Body::empty())
            .unwrap()
    };
    let response = app
        .clone()
        .oneshot(legacy("/wiki/articles/pierwsze-kroki"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::VARY], "Accept-Language, Cookie");
    assert!(body(response).await.contains(r#"<html lang="pl""#));
    assert_eq!(
        app.clone().oneshot(legacy(en)).await.unwrap().status(),
        StatusCode::OK
    );
    for (path, alternate, other) in [(en, pl, "pl"), (pl, en, "en")] {
        let response = get(app.clone(), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        let html = body(response).await;
        let article_header = html
            .split_once(r#"<nav class="op-card" aria-label="#)
            .unwrap()
            .1
            .split_once("</nav>")
            .unwrap()
            .0;
        assert!(article_header.contains(&format!(
            r#"href="{alternate}" lang="{other}" hreflang="{other}""#
        )));
        assert!(html.contains(&format!(
            r#"href="{alternate}" lang="{other}" hreflang="{other}""#
        )));
    }
    assert_eq!(
        get(app.clone(), "/pl/wiki/articles/getting-started")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    repo.transition_with_reason(actor, id, 3, Action::Unpublish, "Review wiki change")
        .await
        .unwrap();
    assert_eq!(get(app.clone(), pl).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        app.oneshot(legacy("/wiki/articles/pierwsze-kroki"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_staff_refuses_second_published_binding() {
    let db = Database::open().await.expect("PostgreSQL required");
    let app = db.app();
    let (cookie, csrf) = editor_session(&app).await;
    let mut articles = Vec::new();
    // Exercise the extended storage path as well as the ordinary short key.
    for binding in [
        "items:test".to_owned(),
        format!("items:{}", "a".repeat(300)),
    ] {
        for suffix in ["first", "second"] {
            let slug = format!("{}-{suffix}", articles.len());
            let form = format!(
                "pl_title=Poradnik&pl_slug={slug}&pl_summary=Opis&pl_markdown=Dragon&en_title=Guide&en_slug={slug}&en_summary=Summary&en_markdown=Dragon"
            );
            let response = post(app.clone(), ARTICLES, &cookie, &csrf, &form).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let edit = response.headers()[header::LOCATION].to_str().unwrap();
            let article = edit.strip_suffix("/edit?lang=en").unwrap().to_owned();
            let edit =
                format!("{form}&lock_version=1&reason=Review+wiki+change&entity_key={binding}");
            assert_eq!(
                post(app.clone(), &article, &cookie, &csrf, &edit)
                    .await
                    .status(),
                StatusCode::SEE_OTHER
            );
            assert_eq!(
                post(
                    app.clone(),
                    &format!("{article}/submit-review"),
                    &cookie,
                    &csrf,
                    "lock_version=2&reason=Review+wiki+change"
                )
                .await
                .status(),
                StatusCode::SEE_OTHER
            );
            let status = if suffix == "first" {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::CONFLICT
            };
            let response = post(
                app.clone(),
                &format!("{article}/publish"),
                &cookie,
                &csrf,
                "lock_version=3&reason=Review+wiki+change",
            )
            .await;
            assert_eq!(response.status(), status);
            if status == StatusCode::CONFLICT {
                assert!(
                    body(response)
                        .await
                        .contains("This entity already has a published guide.")
                );
            }
            articles.push((article, slug));
        }
    }
    for lang in ["pl", "en"] {
        for (index, (_, slug)) in articles.iter().enumerate() {
            let status = if index % 2 == 0 {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(
                get(app.clone(), &format!("/{lang}/wiki/articles/{slug}"))
                    .await
                    .status(),
                status
            );
        }
    }
    let (first, _) = &articles[0];
    let (second, _) = &articles[1];
    assert_eq!(
        post(
            app.clone(),
            &format!("{first}/unpublish"),
            &cookie,
            &csrf,
            "lock_version=4&reason=Review+wiki+change"
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(
            app,
            &format!("{second}/publish"),
            &cookie,
            &csrf,
            "lock_version=3&reason=Review+wiki+change"
        )
        .await
        .status(),
        StatusCode::SEE_OTHER
    );
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_reserves_fixed_legacy_aliases_for_new_editions() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let repo = db.repo();
    let actor = db.context();
    for slug in ["search", "calculators", "places"]
        .into_iter()
        .chain(domain::ENTITY_KINDS)
    {
        let mut articles = input();
        articles[0].slug = slug.into();
        assert!(matches!(
            repo.create(actor, &articles, None, "Guide").await,
            Err(Error::Conflict)
        ));
    }
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_article_alias_selects_published_preferred_edition() {
    use crate::entities::{EntityState, mount};
    use oteryn_web::chrome::{Shell, middleware};

    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    let repo = db.repo();
    let actor = db.context();
    let mut articles = input();
    articles[0].slug = "pierwsze-kroki".into();
    articles[1].slug = "getting-started".into();
    let id = repo.create(actor, &articles, None, "Guide").await.unwrap();
    repo.transition(actor, id, 1, Action::Submit).await.unwrap();
    repo.transition(actor, id, 2, Action::Publish)
        .await
        .unwrap();

    let mut drafts = input();
    drafts[0].slug = "getting-started".into();
    drafts[0].title = "Other guide pl".into();
    drafts[1].slug = "draft-en".into();
    let other_id = repo.create(actor, &drafts, None, "Draft").await.unwrap();

    for enabled in [false, true] {
        let app = mount(
            public_router(db.pool.clone()),
            EntityState::new(db.pool.clone(), enabled),
        )
        .layer(axum::middleware::from_fn_with_state(
            Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(db.pool.clone()),
            },
            middleware,
        ));
        for (lang, canonical_slug, other, slug) in [
            ("pl", "pierwsze-kroki", "en", "getting-started"),
            ("en", "getting-started", "pl", "pierwsze-kroki"),
        ] {
            let response = app
                .clone()
                .oneshot(article_alias_request(slug, lang, other))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{lang}, entities={enabled}"
            );
            assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
            assert_eq!(response.headers()[header::VARY], "Accept-Language, Cookie");
            let html = body(response).await;
            assert!(html.contains(&format!("<h1>Guide {lang}</h1>")));
            let alternate_link = format!(
                r#"href="/{other}/wiki/articles/{slug}" lang="{other}" hreflang="{other}""#
            );
            let article_header = html
                .split_once(r#"<nav class="op-card" aria-label="#)
                .unwrap()
                .1;
            assert!(
                article_header
                    .split_once("</nav>")
                    .unwrap()
                    .0
                    .contains(&alternate_link)
            );
            let footer = html.split_once(r#"<footer class="foot"#).unwrap().1;
            assert!(
                footer
                    .split_once("</footer>")
                    .unwrap()
                    .0
                    .contains(&alternate_link)
            );
            for path in ["wiki", "wiki/search?q=dragon"] {
                let response = get(app.clone(), &format!("/{lang}/{path}")).await;
                assert_eq!(response.status(), StatusCode::OK);
                let html = body(response).await;
                let canonical = format!("/{lang}/wiki/articles/{canonical_slug}");
                assert!(html.contains(&format!(r#"href="{canonical}""#)));
                assert!(!html.contains("draft-"));
                let response = get(app.clone(), &canonical).await;
                assert_eq!(response.status(), StatusCode::OK);
                assert!(
                    body(response)
                        .await
                        .contains(&format!("<h1>Guide {lang}</h1>"))
                );
            }
        }
        for slug in ["draft-en", "missing", "bad%2Fslug"] {
            let response = app
                .clone()
                .oneshot(article_alias_request(slug, "pl", "en"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{slug}");
        }
    }

    repo.transition(actor, id, 3, Action::Unpublish)
        .await
        .unwrap();
    repo.restore(actor, id, 4, 1, "Restore published translation")
        .await
        .unwrap();
    let app = public_router(db.pool.clone());
    let request = || article_alias_request("getting-started", "pl", "en");
    assert_eq!(
        app.clone().oneshot(request()).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    repo.transition(actor, id, 5, Action::Submit).await.unwrap();
    repo.transition(actor, id, 6, Action::Publish)
        .await
        .unwrap();
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await.contains("<h1>Guide pl</h1>"));

    repo.transition(actor, other_id, 1, Action::Submit)
        .await
        .unwrap();
    repo.transition(actor, other_id, 2, Action::Publish)
        .await
        .unwrap();
    let response = app.oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await.contains("<h1>Other guide pl</h1>"));
    db.close().await;
}

#[tokio::test]
async fn postgres_wiki_article_alias_falls_back_to_legacy_source() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let db = Database::open().await.expect("disposable PostgreSQL");
    // The current publisher requires both editions, but the schema permits older single-edition rows.
    sqlx::raw_sql(
        "WITH guide AS (
            INSERT INTO wiki_guides (id, status, published_at)
            VALUES (uuidv7(), 'published', now() - interval '1 year')
            RETURNING id
         )
         INSERT INTO wiki_revisions (id, guide_id, version, locale, title, slug, summary,
                                     markdown, editor, change_note)
         SELECT uuidv7(), id, 1, 'en', 'Legacy source', 'legacy-source', 'Summary',
                'Source text', uuidv7(), '' FROM guide",
    )
    .execute(&db.pool)
    .await
    .unwrap();

    let response = public_router(db.pool.clone())
        .oneshot(article_alias_request("legacy-source", "pl", "en"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await;
    assert!(html.contains(r#"<html lang="en">"#));
    assert!(html.contains("<h1>Legacy source</h1>"));
    assert!(html.contains("Source text"));
    assert!(html.contains(r#"href="/pl/wiki" lang="pl" hreflang="pl""#));
    db.close().await;
}

#[tokio::test]
async fn wiki_article_alias_preserves_cookie_vary_after_entity_mount()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for enabled in [false, true] {
        let app = crate::entities::mount(
            public_router(pool.clone()),
            crate::entities::EntityState::new(pool.clone(), enabled),
        );
        for method in [Method::GET, Method::HEAD] {
            let mut request = article_alias_request("bad%2Fslug", "pl", "en");
            *request.method_mut() = method;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(response.headers()[header::VARY], "Accept-Language, Cookie");
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
    Ok(())
}

fn article_alias_request(slug: &str, preference: &str, accept: &str) -> Request<Body> {
    Request::get(format!("/wiki/articles/{slug}"))
        .header(header::COOKIE, format!("portal_language={preference}"))
        .header(header::ACCEPT_LANGUAGE, accept)
        .body(Body::empty())
        .unwrap()
}
