//! Localized entry pages for the existing setup guide.
use askama::Template;
use axum::{Router, extract::Request, routing::get};
use oteryn_ui::{Chrome, Group, Registry};

use crate::{
    AppState, render,
    surface::{Language, request_chrome},
};

pub(super) fn routes(module_entry_pages: bool) -> Router<AppState> {
    let mut router = Router::new();
    if module_entry_pages {
        return router;
    }
    for lang in [Language::Pl, Language::En] {
        let code = lang.code();

        router = router.route(
            &format!("/{code}/start"),
            get(move |request: Request| async move {
                render(&Start {
                    chrome: request_chrome(&request, lang),
                })
            }),
        );
    }
    router
}

pub fn register(registry: &mut Registry) {
    registry.section(
        true,
        "start",
        "thais-nav-start",
        "start",
        Group::Play,
        false,
    );
    registry.section(
        downloads_enabled(),
        "downloads",
        "shell-downloads",
        "download",
        Group::Play,
        true,
    );
}

fn downloads_enabled() -> bool {
    std::env::var("OTERYN_DOWNLOADS_ENABLED").as_deref() == Ok("true")
}

#[derive(Template)]
#[template(path = "web/start.html")]
struct Start {
    chrome: Chrome,
}
