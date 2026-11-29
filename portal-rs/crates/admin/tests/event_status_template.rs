use askama::Template;

#[derive(Template)]
#[template(
    path = "admin/events/status_select.html",
    config = "src/web_askama.toml"
)]
struct StatusSelect {
    labels: [&'static str; 15],
}

#[test]
fn publication_status_requires_explicit_selection() -> Result<(), askama::Error> {
    let markup = StatusSelect { labels: [""; 15] }.render()?;
    assert!(markup.contains("name=\"status\" required><option value=\"\" selected disabled>"));
    assert!(markup.contains("<option value=\"draft\">"));
    assert!(markup.contains("<option value=\"published\">"));
    Ok(())
}
