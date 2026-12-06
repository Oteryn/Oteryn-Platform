//! Explicit-origin SEO documents. Request Host headers never influence absolute URLs.
use axum::{
    Extension, Router,
    extract::{OriginalUri, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::timeout};

#[derive(Clone, Debug)]
pub struct Seo {
    origin: String,
    pub production: bool,
    pub allow_indexing: bool,
    entries: Vec<Entry>,
}
#[derive(Clone, Debug)]
pub struct Entry {
    pub pl: String,
    pub en: String,
    pub lastmod: String,
}
/// A public document can have one or both currently published locales.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct SitemapPage {
    pub pl: Option<String>,
    pub en: Option<String>,
    pub lastmod: String,
}

/// Publication data provided by the editorial module at request time.
#[derive(Clone, Debug)]
pub enum EditorialSitemap {
    Pages {
        rows: Vec<SitemapPage>,
        include_static: bool,
    },
    Index(usize),
}

fn valid_date(value: &str) -> bool {
    let date = value.as_bytes();
    date.len() == 10
        && date[4] == b'-'
        && date[7] == b'-'
        && date
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
        && ("01"..="12").contains(&&value[5..7])
        && ("01"..="31").contains(&&value[8..10])
}
fn path(value: &str) -> bool {
    value.starts_with('/')
        && !value.starts_with("//")
        && !value.contains(['\\', '?', '#', '"', '<', '>', '&', '%'])
        && !value.chars().any(char::is_whitespace)
        && !value.split('/').any(|s| s == "." || s == "..")
}
fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
impl Seo {
    pub fn new(origin: &str, production: bool) -> Result<Self, &'static str> {
        let uri = origin
            .parse::<axum::http::Uri>()
            .map_err(|_| "invalid origin")?;
        if !matches!(uri.scheme_str(), Some("https" | "http"))
            || uri.authority().is_none()
            || uri.authority().is_some_and(|a| a.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
        {
            return Err("expected an HTTP origin without credentials, path or query");
        }
        Ok(Self {
            origin: origin.trim_end_matches('/').into(),
            production,
            allow_indexing: true,
            entries: Vec::new(),
        })
    }
    /// Modules register only published, enabled public pages, using real modification dates.
    pub fn register(&mut self, entry: Entry) -> Result<(), &'static str> {
        if !valid_date(&entry.lastmod) {
            return Err("invalid sitemap entry");
        }
        self.register_pair(entry)
    }
    fn register_pair(&mut self, entry: Entry) -> Result<(), &'static str> {
        if !path(&entry.pl) || !path(&entry.en) {
            return Err("invalid sitemap entry");
        }
        if self.entries.len() >= 1_000 {
            return Err("too many static sitemap entries");
        }
        if self
            .entries
            .iter()
            .any(|e| e.pl == entry.pl || e.en == entry.en)
        {
            return Err("duplicate sitemap entry");
        }
        self.entries.push(entry);
        Ok(())
    }
    /// Registers localized landing pages whose routes are enabled in this deployment.
    pub fn register_public(&mut self, enabled: bool, route: &str) -> Result<(), &'static str> {
        if enabled {
            self.register_pair(Entry {
                pl: format!("/pl/{route}"),
                en: format!("/en/{route}"),
                lastmod: String::new(),
            })?;
        }
        Ok(())
    }
    pub fn absolute(&self, page: &str) -> Result<String, &'static str> {
        if !path(page) {
            return Err("invalid canonical path");
        }
        Ok(format!("{}{page}", self.origin))
    }
    pub fn canonical(&self, page: &str) -> Result<String, &'static str> {
        Ok(format!(
            "<link rel=\"canonical\" href=\"{}\">",
            escape(&self.absolute(page)?)
        ))
    }
    pub fn hreflang(&self, pl: &str, en: &str) -> Result<String, &'static str> {
        if !path(pl) || !path(en) {
            return Err("invalid alternate path");
        }
        Ok([("pl", pl), ("en", en)]
            .into_iter()
            .map(|(lang, p)| {
                format!(
                    "<link rel=\"alternate\" hreflang=\"{lang}\" href=\"{}{}\">",
                    escape(&self.origin),
                    escape(p)
                )
            })
            .collect())
    }
    pub fn robots(&self) -> String {
        if !self.production || !self.allow_indexing {
            return "User-agent: *\nDisallow: /\n".into();
        }
        format!(
            "User-agent: *\nAllow: /\nSitemap: {}/sitemap.xml\n",
            self.origin
        )
    }
    pub fn sitemap(&self) -> String {
        self.sitemap_with(&[], true)
    }
    fn sitemap_with(&self, editorial: &[SitemapPage], include_static: bool) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\" xmlns:xhtml=\"http://www.w3.org/1999/xhtml\">",
        );
        if include_static {
            for entry in &self.entries {
                self.write_pages(&mut xml, Some(&entry.pl), Some(&entry.en), &entry.lastmod);
            }
        }
        for entry in editorial {
            self.write_pages(
                &mut xml,
                entry.pl.as_deref(),
                entry.en.as_deref(),
                &entry.lastmod,
            );
        }
        xml.push_str("</urlset>");
        xml
    }
    fn sitemap_index(&self, editorial: usize, wiki: usize) -> String {
        let origin = escape(&self.origin);
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">",
        );
        for (route, pages) in [("sitemap.xml", editorial), ("sitemap-wiki.xml", wiki)] {
            for page in 1..=pages {
                xml.push_str(&format!(
                    "<sitemap><loc>{origin}/{route}?page={page}</loc></sitemap>"
                ));
            }
        }
        xml.push_str("</sitemapindex>");
        xml
    }
    fn write_pages(&self, xml: &mut String, pl: Option<&str>, en: Option<&str>, lastmod: &str) {
        if !lastmod.is_empty() && !valid_date(lastmod) {
            return;
        }
        let absolute = |page: &str| {
            let valid_escapes = page.bytes().enumerate().all(|(i, byte)| {
                byte != b'%'
                    || page
                        .as_bytes()
                        .get(i + 1..i + 3)
                        .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            });
            (valid_escapes
                && path(&page.replace('%', "_"))
                && page.parse::<axum::http::Uri>().ok()?.path() == page)
                .then(|| format!("{}{page}", self.origin))
        };
        let pl = pl.and_then(absolute);
        let en = en.and_then(absolute);
        for page in [pl.as_ref(), en.as_ref()].into_iter().flatten() {
            xml.push_str(&format!("<url><loc>{}</loc>", escape(page)));
            if !lastmod.is_empty() {
                xml.push_str(&format!("<lastmod>{lastmod}</lastmod>"));
            }
            if let (Some(pl), Some(en)) = (&pl, &en) {
                for (lang, alternate) in [("pl", pl), ("en", en)] {
                    xml.push_str(&format!(
                        "<xhtml:link rel=\"alternate\" hreflang=\"{lang}\" href=\"{}\"/>",
                        escape(alternate)
                    ));
                }
            }
            xml.push_str("</url>");
        }
    }
}
/// Sitemap source page size in documents (each can emit two URLs).
pub const WIKI_PAGE_SIZE: i64 = 1_000;
pub const MAX_SITEMAP_PAGES: usize = 50_000;

#[derive(serde::Deserialize)]
struct SitemapQuery {
    page: Option<u32>,
}

pub fn router(config: Seo) -> Router {
    router_with_wiki(config, |_| async {
        Ok(EditorialSitemap::Pages {
            rows: Vec::new(),
            include_static: false,
        })
    })
}

/// Add wiki publication reads to the editorial projection provided by the public shell.
pub fn router_with_wiki<F, Fut>(config: Seo, wiki: F) -> Router
where
    F: Fn(Option<u32>) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<EditorialSitemap, StatusCode>> + Send,
{
    let reads = Arc::new(Semaphore::new(2));
    let sitemap = get(
        move |State(seo): State<Seo>,
              OriginalUri(uri): OriginalUri,
              Query(query): Query<SitemapQuery>,
              editorial: Option<Extension<EditorialSitemap>>| {
            let wiki = wiki.clone();
            let reads = reads.clone();
            async move {
                if query
                    .page
                    .is_some_and(|page| !(1..=MAX_SITEMAP_PAGES as u32).contains(&page))
                {
                    return StatusCode::BAD_REQUEST.into_response();
                }

                let wiki_child = uri.path() == "/sitemap-wiki.xml";
                let editorial = editorial.map_or(
                    EditorialSitemap::Pages {
                        rows: Vec::new(),
                        include_static: query.page.is_none_or(|page| page == 1),
                    },
                    |Extension(entries)| entries,
                );
                if !wiki_child && query.page.is_some() {
                    return render(&seo, editorial);
                }

                let wiki = {
                    let Ok(_permit) = reads.try_acquire() else {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    };
                    match timeout(Duration::from_secs(5), wiki(query.page)).await {
                        Ok(Ok(entries)) => entries,
                        Ok(Err(status)) => return status.into_response(),
                        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    }
                };
                if wiki_child {
                    return match (query.page, wiki) {
                        (Some(_), EditorialSitemap::Pages { rows, .. }) if !rows.is_empty() => {
                            xml(seo.sitemap_with(&rows, false))
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    };
                }
                match (editorial, wiki) {
                    (
                        EditorialSitemap::Pages {
                            mut rows,
                            include_static,
                        },
                        EditorialSitemap::Pages { rows: wiki, .. },
                    ) => {
                        rows.extend(wiki);
                        xml(seo.sitemap_with(&rows, include_static))
                    }
                    (editorial, wiki) => {
                        let editorial = page_count(&editorial);
                        let wiki = page_count(&wiki);
                        if editorial.saturating_add(wiki) > MAX_SITEMAP_PAGES {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        xml(seo.sitemap_index(editorial, wiki))
                    }
                }
            }
        },
    );
    Router::new()
        .route(
            "/robots.txt",
            get(async |State(s): State<Seo>| {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    s.robots(),
                )
            }),
        )
        .route("/sitemap.xml", sitemap.clone())
        .route("/sitemap-wiki.xml", sitemap)
        .with_state(config)
}

fn page_count(sitemap: &EditorialSitemap) -> usize {
    match sitemap {
        EditorialSitemap::Index(pages) => *pages,
        EditorialSitemap::Pages {
            rows,
            include_static,
        } => usize::from(*include_static || !rows.is_empty()),
    }
}

fn render(seo: &Seo, sitemap: EditorialSitemap) -> Response {
    match sitemap {
        EditorialSitemap::Pages {
            rows,
            include_static,
        } => xml(seo.sitemap_with(&rows, include_static)),
        EditorialSitemap::Index(pages) => xml(seo.sitemap_index(pages, 0)),
    }
}

fn xml(body: String) -> Response {
    if body.len() > 52_428_800 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn t43_sitemap_combines_enabled_routes_and_published_editions()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut seo = Seo::new("https://portal.example", true)?;
        seo.register_public(true, "news")?;
        seo.register_public(false, "download")?;
        let app = router_with_wiki(seo, |_| async {
            Ok(EditorialSitemap::Pages {
                rows: vec![SitemapPage {
                    en: Some("/en/wiki/items/steel%20sword".into()),
                    pl: Some("/pl/wiki/items/steel%20sword".into()),
                    lastmod: "2026-11-08".into(),
                }],
                include_static: false,
            })
        })
        .layer(Extension(EditorialSitemap::Pages {
            rows: vec![SitemapPage {
                en: Some("/en/pages/guide".into()),
                pl: Some("/pl/pages/poradnik".into()),
                lastmod: "2026-11-07".into(),
            }],
            include_static: true,
        }));
        let response = app
            .oneshot(Request::get("/sitemap.xml").body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 128_000).await?;
        let xml = std::str::from_utf8(&body)?;
        assert_eq!(xml.matches("<url>").count(), 6);
        assert!(xml.contains(r#"hreflang="en" href="https://portal.example/en/pages/guide""#));
        assert!(xml.contains(r#"hreflang="pl" href="https://portal.example/pl/pages/poradnik""#));
        assert!(xml.contains(r#"<loc>https://portal.example/en/wiki/items/steel%20sword</loc>"#));
        assert!(!xml.contains("/download"));
        Ok(())
    }

    #[tokio::test]
    async fn t43_sitemap_index_links_to_bounded_children() -> Result<(), Box<dyn std::error::Error>>
    {
        let seo = Seo::new("https://portal.example", true)?;
        let app = router_with_wiki(seo, |page| async move {
            let Some(page) = page else {
                return Ok(EditorialSitemap::Index(2));
            };
            let count = match page {
                1 => WIKI_PAGE_SIZE,
                2 => 1,
                _ => 0,
            };
            let rows = (0..count)
                .map(|i| SitemapPage {
                    pl: Some(format!("/pl/wiki/items/{page}-{i}")),
                    en: Some(format!("/en/wiki/items/{page}-{i}")),
                    lastmod: "2026-11-08".into(),
                })
                .collect();
            Ok(EditorialSitemap::Pages {
                rows,
                include_static: false,
            })
        });
        for (path, tag, count) in [
            ("/sitemap.xml", "<sitemap>", 3),
            ("/sitemap-wiki.xml?page=1", "<url>", 2_000),
            ("/sitemap-wiki.xml?page=2", "<url>", 2),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1_000_000).await?;
            let xml = std::str::from_utf8(&body)?;
            assert_eq!(xml.matches(tag).count(), count);
            if path == "/sitemap.xml" {
                for child in [
                    "/sitemap.xml?page=1",
                    "/sitemap-wiki.xml?page=1",
                    "/sitemap-wiki.xml?page=2",
                ] {
                    assert!(xml.contains(&format!("<loc>https://portal.example{child}</loc>")));
                }
            }
        }
        for (path, status) in [
            ("/sitemap-wiki.xml?page=3", StatusCode::NOT_FOUND),
            ("/sitemap-wiki.xml?page=0", StatusCode::BAD_REQUEST),
            ("/sitemap-wiki.xml?page=50001", StatusCode::BAD_REQUEST),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status);
        }
        Ok(())
    }

    #[test]
    fn documents_and_bad_input() -> Result<(), &'static str> {
        let mut seo = Seo::new("https://portal.example", false)?;
        assert!(seo.robots().contains("Disallow: /"));
        seo.production = true;
        assert!(seo.robots().contains("Allow: /"));
        seo.allow_indexing = false;
        assert!(seo.robots().contains("Disallow: /"));
        seo.register(Entry {
            pl: "/pl/news".into(),
            en: "/en/news".into(),
            lastmod: "2026-11-05".into(),
        })?;
        let xml = seo.sitemap();
        assert!(xml.contains("hreflang=\"pl\""));
        assert!(xml.contains("hreflang=\"en\""));
        assert!(xml.ends_with("</urlset>"));
        assert_eq!(xml.matches("<url>").count(), 2);
        assert_eq!(xml.matches("<xhtml:link ").count(), 4);
        assert!(
            seo.register(Entry {
                pl: "//evil.example".into(),
                en: "/en/news".into(),
                lastmod: "bad".into()
            })
            .is_err()
        );
        assert!(
            seo.canonical("/pl/news")?
                .contains("https://portal.example/pl/news")
        );
        assert!(
            seo.hreflang("/pl/news", "/en/news")?
                .contains("hreflang=\"en\"")
        );

        assert!(seo.canonical("//evil.example").is_err());
        assert!(seo.hreflang("/pl", "\"bad").is_err());
        assert!(Seo::new("https://portal.example/path", true).is_err());
        Ok(())
    }
}
