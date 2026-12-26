//! Player help: main topics, their subtopics and the questions listed under each.
//!
//! The order and grouping are fixed here; the questions and answers are CMS
//! pages. A published question that no subtopic lists stays reachable under
//! "More questions" of a main topic chosen by the first word of its slug.
use super::{PublicPages, text};
use askama::Template;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use oteryn_web::chrome::AlternateUrl;
use serde::Deserialize;
use sqlx::PgPool;

const PAGE_SIZE: u32 = 100;
const MAX_PAGE: u32 = 1_000;
const MAX_SEARCH_CHARS: usize = 100;
const MAX_SEARCH_WORDS: usize = 8;

struct Topic {
    key: &'static str,
    subtopics: &'static [Topic],
    questions: &'static [&'static str],
}

const fn group(key: &'static str, subtopics: &'static [Topic]) -> Topic {
    Topic {
        key,
        subtopics,
        questions: &[],
    }
}

const fn list(key: &'static str, questions: &'static [&'static str]) -> Topic {
    Topic {
        key,
        subtopics: &[],
        questions,
    }
}

const TOPICS: &[Topic] = &[
    group(
        "account",
        &[
            group(
                "account-lost",
                &[
                    list(
                        "password-lost",
                        &[
                            "account-access",
                            "password-email",
                            "password-backup-email",
                            "password-recovery-key",
                            "password-nothing",
                        ],
                    ),
                    list(
                        "hacked",
                        &[
                            "account-hacked",
                            "account-email-hacked",
                            "account-safety",
                            "account-hacker-info",
                        ],
                    ),
                    list(
                        "email-forgotten",
                        &["account-email-forgotten", "account-email-lost"],
                    ),
                    list(
                        "recovery-key",
                        &[
                            "account-recovery-key",
                            "account-recovery-key-new",
                            "account-recovery-codes",
                            "account-message-missing",
                        ],
                    ),
                    list(
                        "authenticator",
                        &[
                            "account-authenticator-lost",
                            "account-authenticator-and-key-lost",
                            "account-authenticator-refused",
                            "account-authenticator-email",
                        ],
                    ),
                    list("frozen", &["account-frozen"]),
                ],
            ),
            list(
                "auctions",
                &[
                    "bazaar-sell",
                    "bazaar-bid",
                    "bazaar-requirements",
                    "bazaar-what-included",
                    "bazaar-cancel",
                    "bazaar-cancel-bid",
                    "bazaar-cancelled",
                    "bazaar-direct",
                    "bazaar-fee",
                    "bazaar-coins-locked",
                    "bazaar-coins-wait",
                    "bazaar-world-transfer",
                    "bazaar-main-character",
                ],
            ),
            list(
                "characters",
                &[
                    "character-create",
                    "character-name-taken",
                    "character-old-name",
                    "character-rename",
                    "character-services",
                    "character-privacy",
                ],
            ),
            list(
                "two-factor",
                &[
                    "account-two-factor",
                    "account-two-factor-off",
                    "account-two-factor-move",
                    "account-passkeys",
                ],
            ),
            list(
                "world-transfer",
                &[
                    "character-world-transfer",
                    "world-merge",
                    "world-merge-house",
                    "world-merge-transfer",
                ],
            ),
            list(
                "account-data",
                &["account-password-change", "account-email-change"],
            ),
            list(
                "registration",
                &[
                    "account-create",
                    "account-email-confirm",
                    "account-registration-data",
                ],
            ),
            list(
                "deletion",
                &[
                    "account-delete",
                    "account-delete-automatic",
                    "character-delete",
                ],
            ),
        ],
    ),
    group(
        "payments",
        &[
            list("fraud", &["payment-stolen-card", "payment-chargeback"]),
            list(
                "methods",
                &[
                    "payment-methods",
                    "payment-bank-transfer",
                    "payment-method-blocked",
                    "payment-paypal",
                    "payment-resellers",
                ],
            ),
            list(
                "orders",
                &[
                    "payment-order",
                    "premium-buy",
                    "payment-card-refused",
                    "payment-not-arrived",
                    "premium-short",
                    "payment-for-others",
                    "payment-review",
                    "payment-cancel-order",
                ],
            ),
            list(
                "refunds",
                &[
                    "refund-money",
                    "premium-wrong-account",
                    "premium-refund",
                    "refund-recovery-key",
                    "premium-move",
                ],
            ),
        ],
    ),
    group(
        "coins",
        &[
            list("codes", &["coins-code"]),
            list("tokens", &["coins-crypto"]),
            list(
                "coins-general",
                &[
                    "coins-what",
                    "coins-buy",
                    "coins-transferable",
                    "coins-expire",
                ],
            ),
            list(
                "coins-problems",
                &[
                    "coins-missing",
                    "coins-transfer",
                    "coins-cannot-send",
                    "coins-wrong-account",
                    "coins-market",
                ],
            ),
            list(
                "store-refunds",
                &[
                    "store-refund-items",
                    "store-refund-service",
                    "store-refund-outfit",
                    "store-refund-hireling",
                    "store-refund-world-transfer",
                ],
            ),
        ],
    ),
    group(
        "gameplay",
        &[
            list(
                "companion",
                &["game-companion-app", "game-companion-notifications"],
            ),
            list("quests", &["game-quest-item"]),
            list(
                "houses",
                &[
                    "game-house-get",
                    "game-house-bid-zero",
                    "game-house-unoccupied",
                    "game-house-remove-player",
                    "game-house-items-left",
                    "game-house-lost",
                    "game-house-won-not-received",
                    "game-house-cannot-bid",
                ],
            ),
            list(
                "world-types",
                &["game-worlds", "game-world-types", "game-world-experimental"],
            ),
            list(
                "combat",
                &[
                    "game-prey",
                    "game-shared-experience",
                    "game-shared-experience-unequal",
                    "game-damage-types",
                    "game-secure-mode",
                    "game-skulls",
                    "game-death-penalty",
                    "game-death-missing",
                ],
            ),
            list("titles", &["game-titles", "account-badges"]),
            list("guilds", &["game-guild-join", "game-guild-disband"]),
            list(
                "mechanics",
                &[
                    "game-vocation",
                    "game-loyalty",
                    "game-daily-reward",
                    "game-offline-training",
                    "game-forge",
                    "game-parcel",
                    "game-item-dustbin",
                    "game-screenshots",
                    "game-stamina",
                    "game-soul-points",
                    "game-safe-trade",
                    "game-marriage",
                ],
            ),
            list(
                "test-server",
                &[
                    "game-test-server",
                    "game-test-server-password",
                    "game-test-server-premium",
                ],
            ),
            list(
                "premium",
                &["premium-promotion", "premium-ends-area", "premium-ends"],
            ),
            list("ideas", &["ticket-ideas"]),
        ],
    ),
    group(
        "technical",
        &[
            list(
                "protection",
                &[
                    "client-anticheat",
                    "client-data-collected",
                    "client-blocked-antivirus",
                ],
            ),
            list(
                "bugs",
                &[
                    "client-report-bug",
                    "client-report-crash",
                    "client-crash",
                    "client-compensation",
                ],
            ),
            list(
                "game-login",
                &[
                    "client-login",
                    "client-maintenance",
                    "client-too-many-attempts",
                    "client-no-connection",
                    "client-windows-start",
                ],
            ),
            list("connection", &["client-lag", "client-kicked"]),
            list(
                "client",
                &[
                    "client-download",
                    "client-cpu",
                    "client-settings-folder",
                    "client-controls",
                ],
            ),
            list(
                "linux",
                &[
                    "client-linux",
                    "client-linux-graphics",
                    "client-linux-keyboard",
                ],
            ),
            list("mac", &["client-mac"]),
            list("website", &["game-no-data"]),
        ],
    ),
    group(
        "rules",
        &[
            list(
                "reporting",
                &[
                    "rules-report-player",
                    "rules-bots",
                    "rules-report-name",
                    "rules-report-statement",
                    "rules-report-content",
                ],
            ),
            list(
                "punishments",
                &["rules-punishment", "rules-name-lock", "rules-acknowledged"],
            ),
            list("record", &["rules-record", "rules-categories"]),
            list("contact", &["ticket-create", "ticket-replies"]),
        ],
    ),
];

/// Shown on the overview. Both lists are chosen by hand; no views are counted.
const HOT: &[&str] = &[
    "account-access",
    "client-report-bug",
    "coins-buy",
    "client-maintenance",
    "account-two-factor",
    "bazaar-coins-wait",
    "account-safety",
];
const FIRST_STEPS: &[&str] = &[
    "account-create",
    "client-download",
    "character-create",
    "game-vocation",
    "game-worlds",
    "premium-buy",
];

/// Main topic, by first slug word, of a published question that no subtopic lists.
/// Any other word belongs to the last topic.
const OTHER_TOPICS: &[(&str, &[&str])] = &[
    (
        "account",
        &["account", "bazaar", "character", "password", "world"],
    ),
    ("payments", &["payment", "premium", "refund"]),
    ("coins", &["coins", "store"]),
    ("gameplay", &["game"]),
    ("technical", &["client"]),
    ("rules", &[]),
];

/// The topics leading to the wanted one, which comes last.
fn find(topics: &'static [Topic], wanted: &impl Fn(&Topic) -> bool) -> Option<Vec<&'static Topic>> {
    topics.iter().find_map(|topic| {
        if wanted(topic) {
            return Some(vec![topic]);
        }
        let mut path = find(topic.subtopics, wanted)?;
        path.insert(0, topic);
        Some(path)
    })
}

fn questions(topics: &'static [Topic]) -> Vec<&'static str> {
    topics
        .iter()
        .flat_map(|topic| {
            let mut all = topic.questions.to_vec();
            all.extend(questions(topic.subtopics));
            all
        })
        .collect()
}

fn first_word(slug: &str) -> &str {
    slug.split('-').next().unwrap_or_default()
}

fn label(lang: &str, topic: &str) -> String {
    text(lang, &format!("faq-topic-{topic}"))
}

pub(super) struct Link {
    pub(super) url: String,
    pub(super) label: String,
}

fn topic_link(lang: &str, topic: &str) -> Link {
    Link {
        url: format!("/{lang}/faq?topic={topic}"),
        label: label(lang, topic),
    }
}

fn overview_link(lang: &str) -> Link {
    Link {
        url: format!("/{lang}/faq"),
        label: text(lang, "faq-overview"),
    }
}

fn question_link(lang: &str, (slug, question): (String, String)) -> Link {
    Link {
        url: format!("/{lang}/faq/{slug}"),
        label: question,
    }
}

/// "Write to us": tickets when they can be opened, otherwise the support page.
fn contact(lang: &str, tickets: bool) -> String {
    let path = if tickets {
        "support/tickets/create"
    } else {
        "support"
    };
    format!("/{lang}/{path}")
}

/// Published question titles, in the order of `slugs`.
async fn published(
    pool: &PgPool,
    lang: &str,
    slugs: &[&str],
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT wanted.slug, e.title
           FROM unnest($2::text[]) WITH ORDINALITY AS wanted(slug, position)
           JOIN pages p ON p.slug = 'faq-' || wanted.slug
           JOIN editorial_pages e ON e.page_id = p.id
           JOIN editorial_pages source ON source.page_id = p.id AND source.locale = 'en'
          WHERE e.locale = $1
            AND e.published_at <= now() AND source.published_at <= now()
            AND (e.expires_at IS NULL OR now() < e.expires_at)
            AND (source.expires_at IS NULL OR now() < source.expires_at)
            AND (e.locale = 'en' OR e.source_revision = source.revision)
          ORDER BY wanted.position",
    )
    .bind(lang)
    .bind(slugs)
    .fetch_all(pool)
    .await
}

/// One page of published questions that no subtopic lists, plus one row to
/// tell whether another page follows.
async fn unlisted(
    pool: &PgPool,
    lang: &str,
    main_topic: &str,
    page: u32,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let words = OTHER_TOPICS
        .iter()
        .find(|(topic, _)| *topic == main_topic)
        .map_or(&[][..], |(_, words)| *words);
    // The last topic also takes every word that belongs to no other topic.
    let claimed: Vec<&str> = OTHER_TOPICS
        .iter()
        .flat_map(|(_, words)| words.iter().copied())
        .collect();
    sqlx::query_as(
        "SELECT substring(p.slug FROM 5), e.title
           FROM pages p
           JOIN editorial_pages e ON e.page_id = p.id
           JOIN editorial_pages source ON source.page_id = p.id AND source.locale = 'en'
          WHERE p.slug LIKE 'faq-%' AND e.locale = $1
            AND substring(p.slug FROM 5) <> ALL($2)
            AND CASE WHEN cardinality($3::text[]) = 0
                     THEN split_part(p.slug, '-', 2) <> ALL($4)
                     ELSE split_part(p.slug, '-', 2) = ANY($3) END
            AND e.published_at <= now() AND source.published_at <= now()
            AND (e.expires_at IS NULL OR now() < e.expires_at)
            AND (source.expires_at IS NULL OR now() < source.expires_at)
            AND (e.locale = 'en' OR e.source_revision = source.revision)
          ORDER BY p.slug LIMIT $5 OFFSET $6",
    )
    .bind(lang)
    .bind(questions(TOPICS))
    .bind(words)
    .bind(claimed)
    .bind(i64::from(PAGE_SIZE) + 1)
    .bind(i64::from(page) * i64::from(PAGE_SIZE))
    .fetch_all(pool)
    .await
}

/// Lower case without Polish marks, so "haslo" finds "hasło". The query folds
/// the stored text the same way.
fn search_words(input: &str) -> Vec<String> {
    let folded: String = input
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    folded
        .split_whitespace()
        .take(MAX_SEARCH_WORDS)
        .map(str::to_owned)
        .collect()
}

/// Questions whose title or answer has every word; title matches come first.
async fn search(
    pool: &PgPool,
    lang: &str,
    words: &[String],
    page: u32,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    // Preserve link labels, omitting inline destinations, reference definitions and tags.
    sqlx::query_as(
        r"SELECT substring(p.slug FROM 5), e.title
           FROM pages p
           JOIN editorial_pages e ON e.page_id = p.id
           JOIN editorial_pages source ON source.page_id = p.id AND source.locale = 'en'
          CROSS JOIN LATERAL (
                SELECT regexp_replace(e.body,
                    $pattern$(?n)^ {0,3}\[[^]]+\]:[^\n]*|\]\(([^()]|\([^()]*\))*\)|\]\[[^]]*\]|</?[[:alpha:]][^>]*>$pattern$,
                    ' ', 'g') AS body
          ) visible
          CROSS JOIN LATERAL (
                SELECT lower(translate(e.title, 'ĄĆĘŁŃÓŚŹŻąćęłńóśźż', 'ACELNOSZZacelnoszz')) AS title,
                       lower(translate(visible.body, 'ĄĆĘŁŃÓŚŹŻąćęłńóśźż', 'ACELNOSZZacelnoszz')) AS body
          ) folded
          CROSS JOIN LATERAL (
                SELECT count(*) FILTER (WHERE strpos(folded.title, word) > 0) AS in_title,
                       bool_and(strpos(folded.title, word) > 0 OR strpos(folded.body, word) > 0) AS found
                  FROM unnest($2::text[]) AS word
          ) match
          WHERE p.slug LIKE 'faq-%' AND e.locale = $1 AND match.found
            AND e.published_at <= now() AND source.published_at <= now()
            AND (e.expires_at IS NULL OR now() < e.expires_at)
            AND (source.expires_at IS NULL OR now() < source.expires_at)
            AND (e.locale = 'en' OR e.source_revision = source.revision)
          ORDER BY match.in_title DESC, p.slug LIMIT $3 OFFSET $4",
    )
    .bind(lang)
    .bind(words)
    .bind(i64::from(PAGE_SIZE) + 1)
    .bind(i64::from(page) * i64::from(PAGE_SIZE))
    .fetch_all(pool)
    .await
}

/// Drops the extra row and says whether there was one.
fn cut(entries: &mut Vec<(String, String)>, page: u32) -> bool {
    let more = entries.len() > PAGE_SIZE as usize && page < MAX_PAGE;
    entries.truncate(PAGE_SIZE as usize);
    more
}

/// Where an answer belongs: the way back to the overview and its neighbours.
pub(super) struct Place {
    pub(super) trail: Vec<Link>,
    pub(super) siblings: Vec<Link>,
    pub(super) contact: String,
}

pub(super) async fn place(
    pool: &PgPool,
    lang: &str,
    slug: &str,
    tickets: bool,
) -> Result<Place, sqlx::Error> {
    let path = find(TOPICS, &|topic| topic.questions.contains(&slug)).unwrap_or_else(|| {
        let main = OTHER_TOPICS
            .iter()
            .find(|(_, words)| words.contains(&first_word(slug)))
            .or(OTHER_TOPICS.last())
            .map_or("", |(topic, _)| *topic);
        find(TOPICS, &|topic| topic.key == main).unwrap_or_default()
    });
    let others: Vec<&str> = path
        .last()
        .map_or(&[][..], |topic| topic.questions)
        .iter()
        .copied()
        .filter(|other| *other != slug)
        .collect();
    let siblings = published(pool, lang, &others).await?;
    let mut trail = vec![overview_link(lang)];
    trail.extend(path.iter().map(|topic| topic_link(lang, topic.key)));
    Ok(Place {
        trail,
        siblings: siblings
            .into_iter()
            .map(|entry| question_link(lang, entry))
            .collect(),
        contact: contact(lang, tickets),
    })
}

#[derive(Deserialize)]
pub(super) struct FaqQuery {
    #[serde(default)]
    page: u32,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    q: String,
}

struct Section {
    link: Link,
    subtopics: Vec<Link>,
}

struct Block {
    heading: String,
    links: Vec<Link>,
}

#[derive(Template)]
#[template(path = "pages/faq.html", config = "src/pages/askama.toml")]
struct FaqPage<'a> {
    lang: &'a str,
    title: String,
    /// Links above the current page; empty on the overview.
    trail: Vec<Link>,
    query: &'a str,
    /// Main topics, on the overview only.
    sections: Vec<Section>,
    boxes: Vec<Block>,
    subtopics: Vec<Link>,
    questions: Vec<Link>,
    more_questions: Vec<Link>,
    /// Said instead of an empty list.
    empty: String,
    previous: Option<String>,
    next: Option<String>,
    contact: String,
}

impl FaqPage<'_> {
    fn t(&self, key: &str) -> String {
        text(self.lang, key)
    }
}

fn blank<'a>(lang: &'a str, state: &PublicPages, query: &'a str) -> FaqPage<'a> {
    FaqPage {
        lang,
        title: text(lang, "faq-title"),
        trail: vec![],
        query,
        sections: vec![],
        boxes: vec![],
        subtopics: vec![],
        questions: vec![],
        more_questions: vec![],
        empty: String::new(),
        previous: None,
        next: None,
        contact: contact(lang, state.actions.tickets),
    }
}

fn selection_query(key: &str, value: &str, page: u32) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair(key, value);
    if page > 0 {
        query.append_pair("page", &page.to_string());
    }
    format!("?{}", query.finish())
}

pub(super) async fn index(state: &PublicPages, lang: &str, query: FaqQuery) -> Response {
    if query.page > MAX_PAGE || query.q.chars().count() > MAX_SEARCH_CHARS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let words = search_words(&query.q);
    let page = if !words.is_empty() {
        search_page(state, lang, &query, &words).await
    } else if !query.topic.is_empty() {
        topic_page(state, lang, &query).await
    } else if query.page == 0 {
        overview(state, lang).await.map(Some)
    } else {
        Ok(None)
    };
    match page {
        Ok(Some(page)) => {
            let suffix = if !words.is_empty() {
                selection_query("q", &query.q, query.page)
            } else if !query.topic.is_empty() {
                selection_query("topic", &query.topic, query.page)
            } else {
                String::new()
            };
            let mut response = oteryn_web::render(&page);
            response
                .extensions_mut()
                .insert(AlternateUrl::localized(lang, "/faq", &suffix));
            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// Subtopics with at least one published question.
fn visible<'a>(
    topic: &'static Topic,
    entries: &'a [(String, String)],
) -> impl Iterator<Item = &'static Topic> + 'a {
    topic.subtopics.iter().filter(|subtopic| {
        questions(std::slice::from_ref(*subtopic))
            .iter()
            .any(|slug| entries.iter().any(|(entry, _)| entry == slug))
    })
}

async fn overview<'a>(state: &PublicPages, lang: &'a str) -> Result<FaqPage<'a>, sqlx::Error> {
    let entries = published(&state.pool, lang, &questions(TOPICS)).await?;
    let mut page = blank(lang, state, "");
    page.sections = TOPICS
        .iter()
        .map(|topic| Section {
            link: topic_link(lang, topic.key),
            subtopics: visible(topic, &entries)
                .map(|subtopic| topic_link(lang, subtopic.key))
                .collect(),
        })
        .collect();
    page.boxes = [("faq-hot", HOT), ("faq-first-steps", FIRST_STEPS)]
        .into_iter()
        .map(|(heading, slugs)| Block {
            heading: text(lang, heading),
            links: slugs
                .iter()
                .filter_map(|slug| entries.iter().find(|(entry, _)| entry == slug))
                .map(|entry| question_link(lang, entry.clone()))
                .collect(),
        })
        .filter(|list| !list.links.is_empty())
        .collect();
    Ok(page)
}

async fn topic_page<'a>(
    state: &PublicPages,
    lang: &'a str,
    query: &'a FaqQuery,
) -> Result<Option<FaqPage<'a>>, sqlx::Error> {
    let Some(path) = find(TOPICS, &|topic| topic.key == query.topic) else {
        return Ok(None);
    };
    let Some((topic, above)) = path.split_last() else {
        return Ok(None);
    };
    let topic = *topic;
    let main = above.is_empty();
    let mut other = if main {
        unlisted(&state.pool, lang, topic.key, query.page).await?
    } else {
        vec![]
    };
    if query.page != 0 && other.is_empty() {
        return Ok(None);
    }
    let more = cut(&mut other, query.page);
    let entries = published(&state.pool, lang, &questions(std::slice::from_ref(topic))).await?;
    let mut page = blank(lang, state, "");
    page.title = label(lang, topic.key);
    page.trail = vec![overview_link(lang)];
    page.trail
        .extend(above.iter().map(|topic| topic_link(lang, topic.key)));
    page.subtopics = visible(topic, &entries)
        .map(|subtopic| topic_link(lang, subtopic.key))
        .collect();
    page.questions = entries
        .into_iter()
        .filter(|(slug, _)| topic.questions.contains(&slug.as_str()))
        .map(|entry| question_link(lang, entry))
        .collect();
    page.more_questions = other
        .into_iter()
        .map(|entry| question_link(lang, entry))
        .collect();
    if page.subtopics.is_empty() && page.questions.is_empty() && page.more_questions.is_empty() {
        page.empty = text(lang, "faq-empty");
    }
    let address = |page: u32| format!("?topic={}&page={page}", topic.key);
    page.previous = query.page.checked_sub(1).map(address);
    page.next = more.then(|| address(query.page + 1));
    Ok(Some(page))
}

async fn search_page<'a>(
    state: &PublicPages,
    lang: &'a str,
    query: &'a FaqQuery,
    words: &[String],
) -> Result<Option<FaqPage<'a>>, sqlx::Error> {
    let mut found = search(&state.pool, lang, words, query.page).await?;
    if query.page != 0 && found.is_empty() {
        return Ok(None);
    }
    let more = cut(&mut found, query.page);
    let mut page = blank(lang, state, &query.q);
    page.title = text(lang, "faq-results");
    page.trail = vec![overview_link(lang)];
    page.questions = found
        .into_iter()
        .map(|entry| question_link(lang, entry))
        .collect();
    if page.questions.is_empty() {
        page.empty = text(lang, "faq-no-results");
    }
    let address = |page: u32| {
        let address = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", &query.q)
            .append_pair("page", &page.to_string())
            .finish();
        format!("?{address}")
    };
    page.previous = query.page.checked_sub(1).map(address);
    page.next = more.then(|| address(query.page + 1));
    Ok(Some(page))
}

#[cfg(test)]
mod tests {
    use super::{FIRST_STEPS, HOT, OTHER_TOPICS, TOPICS, Topic, find, questions, search_words};
    use std::collections::HashSet;

    fn topics(list: &'static [Topic]) -> Vec<&'static Topic> {
        list.iter()
            .flat_map(|topic| {
                let mut all = vec![topic];
                all.extend(topics(topic.subtopics));
                all
            })
            .collect()
    }

    #[test]
    fn every_topic_is_labelled_unique_and_has_questions() {
        let mut keys = HashSet::new();
        for topic in topics(TOPICS) {
            assert!(keys.insert(topic.key), "{} is used twice", topic.key);
            assert!(super::super::valid_slug(topic.key));
            assert!(!questions(std::slice::from_ref(topic)).is_empty());
            assert!(topic.subtopics.is_empty() || topic.questions.is_empty());
            for lang in ["en", "pl"] {
                assert!(!super::label(lang, topic.key).is_empty(), "{}", topic.key);
            }
        }
        let main: Vec<_> = TOPICS.iter().map(|topic| topic.key).collect();
        let other: Vec<_> = OTHER_TOPICS.iter().map(|(topic, _)| *topic).collect();
        assert_eq!(main, other);
    }

    #[test]
    fn every_question_is_listed_once() {
        let all = questions(TOPICS);
        let mut seen = HashSet::new();
        for slug in &all {
            assert!(seen.insert(slug), "{slug} is listed twice");
            assert!(super::super::faq_page_slug(slug).is_some());
        }
        for slug in HOT.iter().chain(FIRST_STEPS) {
            assert!(seen.contains(slug), "{slug} is in no topic");
        }
    }

    #[test]
    fn a_topic_is_found_with_the_topics_above_it() {
        let path = |wanted: &str| {
            find(TOPICS, &|topic| topic.key == wanted)
                .map(|path| path.iter().map(|topic| topic.key).collect::<Vec<_>>())
        };
        assert_eq!(
            path("hacked"),
            Some(vec!["account", "account-lost", "hacked"])
        );
        assert_eq!(path("rules"), Some(vec!["rules"]));
        assert_eq!(path("nothing"), None);
    }

    #[test]
    fn search_ignores_case_polish_marks_and_punctuation() {
        assert_eq!(search_words(" Zmiana HASŁA, 2? "), ["zmiana", "hasla", "2"]);
        assert_eq!(search_words("%_\\\0'"), Vec::<String>::new());
        assert_eq!(search_words("a b c d e f g h i j").len(), 8);
    }
    #[test]
    fn faq_switch_keeps_selected_page() {
        for (key, value, encoded) in [
            ("topic", "rules", "?topic=rules&page=2"),
            ("q", "świat & dom", "?q=%C5%9Bwiat+%26+dom&page=2"),
        ] {
            assert_eq!(super::selection_query(key, value, 2), encoded);
        }
    }
}
