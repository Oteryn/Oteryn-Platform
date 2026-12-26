use super::*;

#[test]
fn faq_links_follow_mounted_sections() {
    let sections = [
        ("houses", "houses"),
        ("guilds", "guilds"),
        ("create-character", "account/characters/new"),
    ];
    for lang in ["en", "pl"] {
        for (enabled, route) in sections {
            let mut registry = oteryn_ui::Registry::default();
            registry.section(
                true,
                enabled,
                "shell-houses",
                route,
                oteryn_ui::Group::Community,
                false,
            );
            let chrome = registry.chrome(lang, "/en/faq", oteryn_ui::Account::Anonymous);
            let actions = PublicActions::default().for_reader(Some(&chrome));
            for (section, path) in sections {
                for suffix in ["", "/detail?world=1"] {
                    let href = format!("/{lang}/{path}{suffix}");
                    let markdown = format!("[link]({href})");
                    let html = render_markdown_with_actions(&markdown, actions, false, None).0;
                    assert_eq!(html.contains("href="), enabled == section, "{href}");
                }
            }
        }
    }
}

#[tokio::test]
async fn faq_navigation_search_and_house_editions() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let app = router_with_actions(pool.clone(), PublicActions::default());
    for (lang, other, phrase) in [
        ("en", "pl", "shows houses and auction information"),
        ("pl", "en", "znajdziesz domy i informacje o aukcjach"),
    ] {
        let (body, current): (String, bool) = sqlx::query_as(
            "SELECT e.body, e.locale='en' OR e.source_revision=en.revision
             FROM pages p JOIN editorial_pages e ON e.page_id=p.id
             JOIN editorial_pages en ON en.page_id=p.id AND en.locale='en'
             WHERE p.slug='faq-game-house-get' AND e.locale=$1",
        )
        .bind(lang)
        .fetch_one(&pool)
        .await?;
        assert!(body.contains(phrase) && current, "{body}");
        for query in ["topic=houses", "q=has%C5%82o+%26+email"] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/faq?{query}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let alternate = response
                .extensions()
                .get::<oteryn_web::chrome::AlternateUrl>()
                .ok_or("missing alternate")?;
            assert_eq!(alternate.0, format!("/{other}/faq?{query}"));
        }
    }
    sqlx::query("UPDATE editorial_pages SET body='[**Widoczna**](/en/hiddenpath) <span title=\"hiddenattr\">tekst</span>'
                 WHERE page_id=(SELECT id FROM pages WHERE slug='faq-game-house-get')")
        .execute(&pool).await?;
    for lang in ["en", "pl"] {
        for (word, found) in [
            ("widoczna", true),
            ("hiddenpath", false),
            ("hiddenattr", false),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/faq?q={word}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert_eq!(
                html.contains(&format!("/{lang}/faq/game-house-get")),
                found,
                "{word}"
            );
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[test]
fn faq_contact_follows_reader_session() {
    let actions = PublicActions {
        tickets: true,
        ..PublicActions::default()
    };
    let registry = oteryn_ui::Registry::default();
    for lang in ["en", "pl"] {
        let signed_in = registry.chrome(
            lang,
            "/en/faq",
            oteryn_ui::Account::SignedIn {
                csrf: String::new(),
                passkeys_eligible: false,
            },
        );
        assert!(actions.for_reader(Some(&signed_in)).tickets);
        assert!(!actions.for_reader(None).tickets);
    }
}

#[tokio::test]
async fn faq_house_update_preserves_staff_editions() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_schema().await?.ok_or("PostgreSQL required")?;
    let earlier = sqlx::migrate::Migrator::with_migrations(
        oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 20261226100000)
            .cloned()
            .collect(),
    );
    earlier.run(&pool).await?;
    sqlx::query(
        "UPDATE editorial_pages SET title='Domy na aukcji'
         WHERE page_id=(SELECT id FROM pages WHERE slug='faq-game-house-get') AND locale='pl'",
    )
    .execute(&pool)
    .await?;
    let editions = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(e) FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         WHERE p.slug='faq-game-house-get' ORDER BY e.locale",
        )
        .fetch_all(&pool)
    };
    let before = editions().await?;
    assert_eq!(before.len(), 2);
    oteryn_db::migrate(&pool).await?;
    assert_eq!(before, editions().await?);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}
