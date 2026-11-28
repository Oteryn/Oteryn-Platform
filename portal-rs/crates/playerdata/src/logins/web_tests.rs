use super::*;

const BOTH_ENABLED: ActionLinks = ActionLinks {
    sessions: true,
    password: true,
};

fn disclosure(language: Language, actions: ActionLinks) -> Result<String, StatusCode> {
    Page {
        lang: language.code(),
        title: text(language, "logins-title")?,
        status: text(language, "logins-empty")?,
        entries: Vec::new(),
        not_me: text(language, "logins-not-me")?,
        security: text(language, "logins-security")?,
        actions,
        sessions: text(language, "logins-sessions")?,
        password: text(language, "logins-password")?,
    }
    .render()
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .split_once("<details>")
    .and_then(|(_, rest)| rest.split_once("</details>"))
    .map(|(details, _)| details.to_owned())
    .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
}

#[test]
fn english_disclosure_links_to_account_actions() -> Result<(), StatusCode> {
    let details = disclosure(Language::En, BOTH_ENABLED)?;
    assert!(details.contains(r#"<a href="/en/account/sessions">Manage web sessions</a>"#));
    assert!(details.contains(r#"<a href="/en/password/change">Change password</a>"#));
    Ok(())
}

#[test]
fn polish_disclosure_links_to_account_actions() -> Result<(), StatusCode> {
    let details = disclosure(Language::Pl, BOTH_ENABLED)?;
    assert!(details.contains(r#"<a href="/pl/account/sessions">Zarządzaj sesjami WWW</a>"#));
    assert!(details.contains(r#"<a href="/pl/password/change">Zmień hasło</a>"#));
    Ok(())
}

#[test]
fn disclosure_omits_each_disabled_account_action() -> Result<(), StatusCode> {
    for (sessions, password) in [(false, false), (true, false), (false, true)] {
        let details = disclosure(Language::En, ActionLinks { sessions, password })?;
        assert_eq!(details.contains(r#"href="/en/account/sessions""#), sessions);
        assert_eq!(details.contains(r#"href="/en/password/change""#), password);
    }
    Ok(())
}
