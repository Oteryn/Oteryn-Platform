use super::*;
use crate::{
    Evidence, State,
    moderation::web::{Locale as ModerationLocale, Reporting},
    search::{
        BazaarSearch, PAGE_SIZE, SearchCandidate, SearchField, SearchFlags, SearchListing,
        SearchQuery, SearchSort, SearchTab, WatchProjection, matches_query,
    },
};
use askama::Template;
use axum::{
    Extension, Form as BrowserForm, Router,
    extract::{Path, Query, State as HttpState},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use oteryn_characters::profile::authority::Authority as CharacterAuthority;
use oteryn_web::session::{BrowserSession, SessionLayer};
use sha2::{Digest, Sha256};
async fn item_pricing(db: &mut PgConnection, listing: &Listing) -> Result<(i64, bool), Error> {
    Ok(sqlx::query_as(include_str!("item_price.sql"))
        .bind(listing.id)
        .bind(listing.price)
        .bind(listing.currency)
        .fetch_one(db)
        .await?)
}

fn unit_price(total: i64, quantity: i64) -> Option<String> {
    if total <= 0 || quantity <= 0 {
        return None;
    }
    let quantity = i128::from(quantity);
    let cents = (i128::from(total) * 100 + quantity / 2) / quantity;
    Some(if cents == 0 {
        "<0.01".into()
    } else if cents % 100 == 0 {
        (cents / 100).to_string()
    } else {
        format!("{}.{:02}", cents / 100, cents % 100)
    })
}

#[test]
fn unit_price_rounds_after_dividing_the_total() {
    assert_eq!(unit_price(10, 3).as_deref(), Some("3.33"));
    assert_eq!(unit_price(1, 8).as_deref(), Some("0.13"));
    assert_eq!(unit_price(1, 1000).as_deref(), Some("<0.01"));
    assert_eq!(unit_price(1, 0), None);
}

#[derive(Debug)]
struct Card {
    id: Uuid,
    name: String,
    snapshot: Option<crate::characters::SaleSnapshot>,
    publication: Option<crate::items::Publication>,
    quantity: i64,
    unit: Option<String>,
    unusual_price: bool,
    ends_at: String,
    kind: String,
    state: String,
    price: i64,
    currency_key: &'static str,
    owner: bool,
    can_bid: bool,
    controls: ListingControls,
    deposit: Option<(String, i64)>,
    status: &'static str,
    sign_in: bool,
    receipt: Option<ReceiptView>,
    return_progress: Option<&'static str>,
    payment: Option<Payment>,
    bid_reserve: Option<i64>,
    sale: Option<SaleAmounts>,
    commission_bps: i64,
    proceeds: Option<Proceeds>,
}
#[derive(Debug, sqlx::FromRow)]
struct SaleAmounts {
    id: Uuid,
    gross: i64,
    commission: i64,
    seller_net: i64,
}
#[derive(Debug)]
struct Proceeds {
    transferable: i64,
    pending: i64,
    pending_by_maturity: Vec<(OffsetDateTime, i64)>,
}
#[derive(Debug)]
struct ReceiptView {
    reason: &'static str,
    amount: Option<i64>,
    deadline: Option<OffsetDateTime>,
    recorded: Option<OffsetDateTime>,
}

fn auction_status(
    state: &str,
    close: Option<&str>,
    refusal: Option<&str>,
    failed: bool,
) -> &'static str {
    match state {
        "annulled" => "payment-annulled",
        "payment_expired" => "payment-expired",
        "awaiting_payment" => "payment-awaiting",
        "returning" => "auction-returning",
        "closing" => "auction-closing",
        "cancelled" if failed => "sale-failed",
        "cancelled" if close == Some("unsold") => "unsold",
        "cancelled" if close == Some("owner_cancel") => "cancelled",
        _ if refusal.is_some() => refusal.map_or("refused", refusal_hint),
        "cancelled" | "expired" => "closed",
        "draft" => "draft",
        "checking" => "checking",
        "finalizing" => "finalizing",
        "completed" => "complete",
        "active" => "active",
        _ => "pending",
    }
}

fn refusal_hint(code: &str) -> &'static str {
    match code {
        "CHAR_CMD_CHARACTER_IN_SESSION" => "leave-game",
        "CHAR_CMD_BAZAAR_STALE_REVISION"
        | "CHAR_CMD_OWNER_MISMATCH"
        | "CHAR_CMD_CHARACTER_NOT_FOUND" => "refresh-asset",
        "CHAR_CMD_CHARACTER_NOT_TRANSFERABLE" | "CHAR_CMD_BAZAAR_ITEM_NOT_TRANSFERABLE" => {
            "not-tradeable"
        }
        "CHAR_CMD_HOUSING_NOT_PREPARED" => "housing",
        "CHAR_CMD_BAZAAR_DESTINATION_UNAVAILABLE" => "destination-unavailable",
        "CHAR_CMD_BAZAAR_OBLIGATION" | "CHAR_CMD_BAZAAR_HOLD_CONFLICT" => "finish-trade",
        "SELLER_BALANCE_OVERFLOW" => "wallet-full",
        _ => "refused",
    }
}

fn funding_reason(reason: &str) -> &'static str {
    match reason {
        "seller_capacity" | "seller_unavailable" => "seller-unavailable",
        "escrow_unavailable" => "return-unconfirmed",
        _ => "window-unavailable",
    }
}

#[derive(Debug)]
struct Payment {
    request: Uuid,
    outstanding: bool,
    applied: i64,
    released: i64,
    payable: bool,
    scoped: bool,
    due: i64,
    deadline: String,
}
#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{{ title }}</title></head><body><header><a href=\"/{{ lang }}/bazaar\">{{ title }}</a> <a href=\"/{{ lang }}/bazaar/discovery\">{{ self.text(\"discovery-title\") }}</a> <a href=\"/{{ lang }}/account/bazaar\">{{ own_label }}</a> {% if crate::activity::enabled() %}<a href=\"/{{ lang }}/account/bazaar/activity?bids=true\">{{ self.bids_label() }}</a> {% endif %}<a href=\"/{{ lang }}/account/bazaar/sell\">{{ sell_label }}</a> <a href=\"/{{ lang }}/bazaar/history\">{{ self.history_text(\"history-title\") }}</a> <a href=\"/{{ lang }}/account/bazaar/history\">{{ self.history_text(\"own-title\") }}</a> <a href=\"/{{ lang }}/bazaar/readiness\">{{ self.readiness_label() }}</a></header><main><h1>{{ title }}</h1>{% if !message.is_empty() %}<p role=\"status\">{{ message }}</p>{% if let Some(key) = guidance %}<p>{{ self.text(key) }}</p>{% endif %}{% endif %}{% if create %}{% if character_listings %}{% include \"bazaar/listing_deposit_quote.html\" %}{% endif %}<form method=\"post\" action=\"/{{ lang }}/account/bazaar/sell\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><input type=\"hidden\" name=\"request_id\" value=\"{{ request }}\">{% if restricted_currency_pairs %}<input type=\"hidden\" name=\"currency\" value=\"PAIR\"><label>{{ self.text(\"auction-type\") }}<select name=\"kind\">{% if character_listings %}<option value=\"character-gold\">{{ character_label }} · {{ self.text(\"gold\") }}</option>{% endif %}<option value=\"item-coins\">{{ item_label }} · {{ self.text(\"coins\") }}</option><option value=\"item-gold\">{{ item_label }} · {{ self.text(\"gold\") }}</option></select></label>{% if character_listings %}<p>{{ self.text(\"character-coins-unavailable\") }}</p>{% endif %}{% else %}<label>{{ kind_label }}<select name=\"kind\">{% if character_listings %}<option value=\"character\">{{ character_label }}</option>{% endif %}<option value=\"item\">{{ item_label }}</option></select></label>{% endif %}<label>{{ world_label }}<input required name=\"world_id\"></label><label>{{ character_label }} ID<input required name=\"seller_character_id\"></label><label>{{ asset_label }}<input required name=\"asset_id\"></label><label>{{ revision_label }}<input name=\"expected_revision\" required value=\"7\"></label><label>{{ quantity_label }}<input name=\"quantity\" required type=\"number\" min=\"1\" value=\"1\"></label><label>{{ definition_label }}<input name=\"definition_key\" value=\"item\"></label><label>{{ version_label }}<input name=\"definition_revision\" value=\"v1\"></label>{% if !restricted_currency_pairs %}<label>{{ currency_label }}<select name=\"currency\"><option value=\"COINS\">{{ self.text(\"coins\") }}</option><option value=\"GOLD\">{{ self.text(\"gold\") }}</option></select></label>{% endif %}<label>{{ price_label }}<input name=\"starting_bid\" required type=\"number\" min=\"1\"></label>{% include \"bazaar/payout_preview.html\" %}<label>{{ days_label }}<input name=\"duration_days\" required type=\"number\" min=\"1\" max=\"14\" value=\"1\"></label><label><input type=\"checkbox\" name=\"publish_snapshot\" value=\"true\" required>{{ consent_label }}</label><button type=\"submit\">{{ sell_label }}</button></form>{% endif %}{% for card in cards %}<article data-listing=\"{{ card.id }}\" data-state=\"{{ card.state }}\"><h2><a href=\"/{{ lang }}/bazaar/{{ card.id }}\">{{ card.name }}</a></h2><p>{% if card.kind == \"character\" %}{{ character_label }}{% else %}{{ item_label }}{% endif %} · {{ card.price }} {{ self.text(card.currency_key) }}{% if let Some(unit) = card.unit %} · {{ unit }} {{ self.text(card.currency_key) }} {{ self.text(\"per-item\") }}{% endif %}</p>{% if card.unusual_price %}<p>{{ self.text(\"unusual-price\") }}</p>{% endif %}<p role=\"status\">{{ self.text(card.status) }}</p>{% if card.state != \"draft\" %}<p>{{ self.text(\"deadline\") }}: {{ card.ends_at }}</p>{% endif %}{% if detail && card.sign_in %}<a href=\"/{{ lang }}/login\">{{ self.text(\"login-bid\") }}</a>{% endif %}{% if card.controls.resume %}<a href=\"/{{ lang }}/account/sudo\">{{ self.text(\"verify-resume\") }}</a>{% endif %}{% include \"bazaar/auction_payment.html\" %}{% if let Some((label, amount)) = card.deposit %}<p>{{ self.text(label) }}: {{ amount }} {{ self.text(\"deposit-coins\") }}</p>{% endif %}{% if detail %}{% if let Some(snapshot) = card.snapshot %}<dl><dt>{{ self.text(\"world\") }}</dt><dd>{{ snapshot.world }}</dd><dt>{{ self.text(\"level\") }}</dt><dd>{{ snapshot.level }}</dd><dt>{{ self.text(\"vocation\") }}</dt><dd>{{ snapshot.vocation }}</dd><dt>{{ self.text(\"health\") }}</dt><dd>{{ snapshot.health }}</dd><dt>{{ self.text(\"health_max\") }}</dt><dd>{{ snapshot.health_max }}</dd><dt>{{ self.text(\"mana\") }}</dt><dd>{{ snapshot.mana }}</dd><dt>{{ self.text(\"mana_max\") }}</dt><dd>{{ snapshot.mana_max }}</dd><dt>{{ self.text(\"capacity_centi_oz\") }}</dt><dd>{{ snapshot.capacity_centi_oz }}</dd><dt>{{ self.text(\"speed\") }}</dt><dd>{{ snapshot.speed }}</dd><dt>{{ self.text(\"experience\") }}</dt><dd>{{ snapshot.experience }}</dd><dt>{{ self.text(\"snapshot_hash\") }}</dt><dd>{{ snapshot.snapshot_hash }}</dd><dt>{{ self.text(\"captured_at\") }}</dt><dd><time data-unix=\"{{ snapshot.captured_at }}\">{{ self.timestamp(snapshot.captured_at) }}</time></dd>{% if let Some(value) = snapshot.created_at %}<dt>{{ self.text(\"created_at\") }}</dt><dd>{{ self.timestamp(value) }}</dd>{% endif %}{% if let Some(value) = snapshot.world_transfer_eligible %}<dt>{{ self.text(\"world_transfer_eligible\") }}</dt><dd>{{ value }}</dd>{% endif %}</dl><h3>{{ self.text(\"skills\") }}</h3><ul>{% for skill in snapshot.skills %}<li>{{ skill.key }}: {{ skill.level }} ({{ self.progress(skill.progress_bps) }})</li>{% endfor %}</ul><ul>{% for value in snapshot.blessings %}<li>{{ value }}</li>{% endfor %}</ul>{% if let Some(values) = snapshot.outfits %}<section><h3>{{ self.text(\"outfits\") }}</h3><ul>{% for value in values %}<li>{{ value.key }}: {{ value.value }}</li>{% endfor %}</ul></section>{% endif %}{% if let Some(values) = snapshot.mounts %}<section><h3>{{ self.text(\"mounts\") }}</h3><ul>{% for value in values %}<li>{{ value.key }}: {{ value.value }}</li>{% endfor %}</ul></section>{% endif %}{% if let Some(values) = snapshot.achievements %}<section><h3>{{ self.text(\"achievements\") }}</h3><ul>{% for value in values %}<li>{{ value.key }}: {{ value.value }}</li>{% endfor %}</ul></section>{% endif %}{% if let Some(values) = snapshot.quests %}<section><h3>{{ self.text(\"quests\") }}</h3><ul>{% for value in values %}<li>{{ value.key }}: {{ value.value }}</li>{% endfor %}</ul></section>{% endif %}{% if let Some(values) = snapshot.items %}<section><h3>{{ self.text(\"items\") }}</h3><ul>{% for value in values %}<li>{{ value.key }}: {{ value.quantity }}</li>{% endfor %}</ul></section>{% endif %}{% if let Some(values) = snapshot.store_grants %}<section><h3>{{ self.text(\"store_grants\") }}</h3><ul>{% for value in values %}<li>{{ value }}</li>{% endfor %}</ul></section>{% endif %}{% endif %}{% if let Some(item) = card.publication %}<dl><dt>{{ quantity_label }}</dt><dd>{{ card.quantity }}</dd>{% for (key,value) in item.attributes %}<dt>{{ self.text(key) }}</dt><dd>{{ value }}</dd>{% endfor %}</dl>{% endif %}{% endif %}{% if can_report %}<p><a href=\"/{{ lang }}/account/bazaar/{{ card.id }}/report\">{{ self.report_label() }}</a></p>{% endif %}{% if featured %}<p><span class=\"op-badge\">{{ self.moderation_text(\"featured\") }}</span></p>{% endif %}{% if let Some(seller) = seller %}<p><a href=\"/{{ lang }}/bazaar/sellers/{{ seller }}\">{{ self.moderation_text(\"seller-profile\") }}</a></p>{% endif %}{% if let Some(href) = feature_link %}<p><a href=\"{{ href }}\">{{ self.moderation_text(\"promote\") }}</a></p>{% endif %}{% if detail && (card.controls.resume || card.controls.can_cancel()) %}<form method=\"post\" action=\"/{{ lang }}/account/bazaar/{{ card.id }}/control\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><input type=\"hidden\" name=\"request_id\" value=\"{{ request }}\">{% if card.controls.resume %}<button name=\"action\" value=\"resume\">{{ resume_label }}</button>{% endif %}{% if card.controls.can_cancel() %}<button name=\"action\" value=\"cancel\">{{ cancel_label }}</button>{% endif %}</form>{% endif %}{% if detail && card.can_bid %}<form method=\"post\" action=\"{% if card.currency_key == \"coins\" && oteryn_wallet::op_auth::enabled() %}/{{ lang }}/shop/authorize-auction/{{ card.id }}{% else %}/{{ lang }}/account/bazaar/{{ card.id }}/bids{% endif %}\"><input type=\"hidden\" name=\"_csrf\" value=\"{{ csrf }}\"><input type=\"hidden\" name=\"request_id\" value=\"{{ request }}\"><label>{{ destination_label }}<input name=\"buyer_character_id\" required></label><label>{{ maximum_label }}<input name=\"maximum\" type=\"number\" min=\"1\" required></label><button type=\"submit\"{% if card.currency_key == \"coins\" && oteryn_wallet::op_auth::enabled() %} name=\"action\" value=\"bid\"{% endif %}>{{ bid_label }}</button></form>{% endif %}</article>{% endfor %}{% if !next.is_empty() %}<a rel=\"next\" href=\"?before={{ next }}\">{{ self.text(\"next\") }}</a>{% endif %}</main></body></html>",
    ext = "html",
    config = "src/characters/askama.toml"
)]
struct Page<'a> {
    lang: &'a str,
    title: String,
    own_label: String,
    sell_label: String,
    resume_label: String,
    cancel_label: String,
    kind_label: String,
    character_label: String,
    item_label: String,
    world_label: String,
    asset_label: String,
    revision_label: String,
    quantity_label: String,
    definition_label: String,
    version_label: String,
    price_label: String,
    currency_label: String,
    days_label: String,
    consent_label: String,
    guidance: Option<&'static str>,
    shop: bool,
    destination_label: String,
    maximum_label: String,
    bid_label: String,
    message: String,
    csrf: String,
    request: Uuid,
    create: bool,
    restricted_currency_pairs: bool,
    character_listings: bool,
    deposit_amount: i64,
    detail: bool,
    featured: bool,
    seller: Option<Uuid>,
    feature_link: Option<String>,
    can_report: bool,
    cards: Vec<Card>,
    next: String,
}
pub(crate) fn translated(lang: &str, key: &str) -> String {
    translated_args(lang, key, None)
}
fn translated_args(lang: &str, key: &str, args: Option<&fluent_bundle::FluentArgs<'_>>) -> String {
    let Ok(id) = lang.parse::<unic_langid::LanguageIdentifier>() else {
        return String::new();
    };
    let mut bundle = fluent_bundle::FluentBundle::new(vec![id]);
    let source = if lang == "pl" {
        include_str!("pl.ftl")
    } else {
        include_str!("en.ftl")
    };
    let Ok(resource) = fluent_bundle::FluentResource::try_new(source.into()) else {
        return String::new();
    };
    if bundle.add_resource(resource).is_err() {
        return String::new();
    }
    bundle
        .get_message(key)
        .and_then(|m| m.value())
        .map(|v| bundle.format_pattern(v, args, &mut vec![]).into_owned())
        .unwrap_or_default()
}
impl<'a> Page<'a> {
    fn bids_label(&self) -> String {
        oteryn_ui::text(self.lang, "bazaar-activity-bids")
    }

    fn readiness_label(&self) -> String {
        crate::characters::http::text(self.lang, "readiness-title")
    }

    fn history_text(&self, key: &str) -> String {
        crate::history::text(self.lang, key)
    }

    fn text(&self, key: &str) -> String {
        translated(self.lang, key)
    }
    fn payment_currency(&self, key: &str) -> String {
        self.text(if key == "gold" { "gold" } else { "coins" })
    }
    fn progress(&self, bps: &u16) -> String {
        format!("{}.{:02}%", bps / 100, bps % 100)
    }
    fn sale_commission_rate(&self, bps: &i64) -> String {
        let percent = format!("{:.2}", *bps as f64 / 100.0);
        let percent = percent.trim_end_matches('0').trim_end_matches('.');
        let percent = if self.lang == "pl" {
            percent.replace('.', ",")
        } else {
            percent.to_owned()
        };
        let mut args = fluent_bundle::FluentArgs::new();
        args.set("rate", format!("{percent}%"));
        translated_args(self.lang, "sale-commission-rate", Some(&args))
    }
    fn moderation_text(&self, key: &str) -> String {
        ModerationLocale(if self.lang == "pl" { "pl" } else { "en" }).text(key)
    }
    fn report_label(&self) -> String {
        ModerationLocale::parse(self.lang)
            .map(|locale| locale.text("report"))
            .unwrap_or_default()
    }
    fn utc_date(&self, date: &OffsetDateTime) -> String {
        oteryn_wallet::view::utc_date(self.lang, *date)
    }
    fn timestamp(&self, value: &u64) -> String {
        i64::try_from(*value)
            .ok()
            .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
            .map_or_else(|| value.to_string(), |time| time.to_string())
    }
    fn new(lang: &'a str) -> Self {
        Self {
            lang,
            title: translated(lang, "title"),
            own_label: translated(lang, "own"),
            resume_label: translated(lang, "resume"),
            cancel_label: translated(lang, "cancel"),
            sell_label: translated(lang, "sell"),
            kind_label: translated(lang, "kind"),
            character_label: translated(lang, "character"),
            item_label: translated(lang, "item"),
            world_label: translated(lang, "world"),
            asset_label: translated(lang, "asset"),
            revision_label: translated(lang, "revision"),
            quantity_label: translated(lang, "quantity"),
            definition_label: translated(lang, "definition"),
            version_label: translated(lang, "version"),
            currency_label: translated(lang, "currency"),
            price_label: translated(lang, "price"),
            days_label: translated(lang, "days"),
            consent_label: translated(lang, "consent"),
            guidance: None,
            shop: std::env::var("OTERYN_SHOP_ENABLED").as_deref() == Ok("true"),
            destination_label: translated(lang, "destination"),
            maximum_label: translated(lang, "maximum"),
            bid_label: translated(lang, "bid"),
            message: String::new(),
            csrf: String::new(),
            request: oteryn_core::new_id(),
            create: false,
            restricted_currency_pairs: false,
            character_listings: false,
            deposit_amount: 0,
            detail: false,
            featured: false,
            seller: None,
            feature_link: None,
            can_report: false,
            cards: vec![],
            next: String::new(),
        }
    }
}
fn answer(page: Page<'_>, status: StatusCode) -> Response {
    match page.render() {
        Ok(body) => (
            status,
            [(header::CACHE_CONTROL, "no-store, private")],
            Html(body),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
fn failure(lang: &str, e: Error) -> Response {
    guided_failure(lang, e, "verify-account")
}

fn guided_failure(lang: &str, e: Error, hint: &'static str) -> Response {
    let mut page = Page::new(lang);
    page.guidance = match e {
        Error::Denied | Error::Invalid => Some(hint),
        Error::Conflict => Some("reload"),
        Error::NotFound => Some("listing-gone"),
        Error::CustodyDrift | Error::DeliveryEvidencePending => Some("checking"),
        Error::Backlog => Some("too-many"),
        _ => None,
    };
    if let Error::OutgoingGuard(refusal) = e {
        page.message = match (lang, refusal) {
            ("pl", oteryn_wallet::Refusal::OutgoingFrozen) => {
                "Wysyłanie monet z tego konta jest zablokowane. Skontaktuj się z pomocą.".into()
            }
            ("pl", oteryn_wallet::Refusal::SensitiveHold { until }) => {
                format!("Wysyłanie monet jest wstrzymane do {until}.")
            }
            (
                "en",
                oteryn_wallet::Refusal::OutgoingFrozen
                | oteryn_wallet::Refusal::SensitiveHold { .. },
            ) => refusal.to_string(),
            (_, oteryn_wallet::Refusal::InsufficientFunds) => {
                translated(lang, "insufficient-funds")
            }
            _ => translated(lang, "verify-account"),
        };
        return answer(page, StatusCode::FORBIDDEN);
    }
    page.message = translated(
        lang,
        if matches!(e, Error::CoinsPendingMaturity) {
            "coins-pending-maturity"
        } else if matches!(e, Error::Unavailable | Error::Database(_) | Error::Backlog) {
            "unavailable"
        } else {
            "denied"
        },
    );
    answer(
        page,
        match e {
            Error::Unavailable | Error::Database(_) | Error::Backlog => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Error::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
            Error::NotFound => StatusCode::NOT_FOUND,
            Error::Conflict | Error::CustodyDrift => StatusCode::CONFLICT,
            _ => StatusCode::FORBIDDEN,
        },
    )
}
fn form_failure(lang: &str, rejection: axum::extract::rejection::FormRejection) -> Response {
    if rejection.status() == StatusCode::UNPROCESSABLE_ENTITY {
        guided_failure(lang, Error::Invalid, "check-form")
    } else {
        rejection.into_response()
    }
}
fn locale(lang: &str) -> Result<(), Error> {
    if matches!(lang, "pl" | "en") {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}
impl Runtime {
    pub fn browser_router(&self) -> Router {
        self.browser_router_from(&|key| std::env::var(key).ok())
    }

    fn browser_router_from(&self, lookup: &dyn Fn(&str) -> Option<String>) -> Router {
        self.browser_router_with(Reporting::from_lookup(&self.pool, lookup))
    }

    pub(crate) fn seller_views(&self, characters: Option<CharacterAuthority>) -> SellerViews {
        SellerViews {
            runtime: self.clone(),
            characters,
        }
    }

    pub(crate) fn promotion_ledger(&self, wallet: bool) -> crate::game::WalletPromotions {
        crate::game::WalletPromotions {
            enabled: wallet,
            authority: self.authority().clone(),
        }
    }

    fn browser_router_with(&self, reporting: Reporting) -> Router {
        let mut sessions = SessionLayer::new(self.pool.clone());
        sessions.csrf.trusted_origins = vec![self.config.public_origin.clone()];
        Router::new()
            .route("/{locale}/bazaar", get(index))
            .route("/{locale}/bazaar/items", get(index))
            .route(
                "/{locale}/bazaar/discovery",
                get(discover).post(set_preference),
            )
            .route("/{locale}/account/bazaar", get(own))
            .route("/{locale}/account/bazaar/sell", get(new).post(create))
            .route("/{locale}/account/bazaar/payout.js", get(payout_script))
            .route("/{locale}/bazaar/items/new", get(new))
            .route("/{locale}/bazaar/{listing}", get(detail))
            .route("/{locale}/bazaar/items/{listing}", get(detail))
            .route("/{locale}/account/bazaar/{listing}/bids", post(bid))
            .route("/{locale}/account/bazaar/{listing}/control", post(control))
            .layer(Extension(reporting))
            .with_state(self.clone())
            .layer(axum::middleware::from_fn_with_state(
                oteryn_web::ratelimit::RateLimiter::new(self.pool.clone()),
                rate,
            ))
            .layer(axum::middleware::from_fn_with_state(
                sessions,
                oteryn_web::session::middleware,
            ))
            .merge(crate::qualification::public_router())
            .merge(crate::stats::router(
                self.clone(),
                crate::stats::StatsFlags { enabled: true },
            ))
    }
    async fn cards(
        &self,
        lang: &str,
        actor: Option<Uuid>,
        listing: Option<Uuid>,
        only_own: bool,
        cursor: Option<(OffsetDateTime, Uuid)>,
    ) -> Result<(Vec<Card>, String), Error> {
        self.config.current()?;
        let mut tx = self.pool.begin().await?;
        crate::locking::listing_gate(&mut tx).await?;
        let mut cards = vec![];
        let (rows, next) = candidate_page(&mut tx, actor, listing, only_own, cursor).await?;
        tx.commit().await?;
        // Bound work to one candidate page; release issuer locks between candidates.
        for candidate in rows {
            let mut tx = self.pool.begin().await?;
            crate::locking::listing_gate(&mut tx).await?;
            sqlx::query("SET LOCAL statement_timeout='2s'")
                .execute(&mut *tx)
                .await?;
            // The index page only identifies candidates. Read action state after
            // taking the same listing lock order as bid, payment and close.
            sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR SHARE")
                .bind(candidate.id)
                .execute(&mut *tx)
                .await?;
            let Some(candidate) =
                candidate_page(&mut tx, actor, Some(candidate.id), only_own, None)
                    .await?
                    .0
                    .pop()
            else {
                continue;
            };
            let row = candidate.row;
            let owner = actor == Some(row.owner);
            let refused = candidate.refusal_code.is_some();
            let cancelling = candidate.cancelling;
            let consent = candidate.publication_consent == Some(true);
            let mut controls =
                if owner && listing.is_some() && candidate.publication_consent.is_some() {
                    ListingControls::read(&mut tx, &row).await?
                } else {
                    ListingControls::default()
                };
            let completed = row.state == State::Completed;
            let payment_buyer = actor.is_some() && actor == candidate.payment_buyer;
            let awaiting_payment = row.state == State::Active
                && candidate.payment_deadline.is_some()
                && !candidate.annulled
                && !candidate.payment_failed
                && !cancelling;
            let published = row.state == State::Active
                && !candidate.payment_failed
                && !candidate.annulled
                && !cancelling
                && consent
                && !refused
                && candidate.payment_deadline.is_none()
                && self
                    .authority()
                    .escrow_ready(&mut tx, &row)
                    .await
                    .map_err(core_error)?;
            let now: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
                .fetch_one(&mut *tx)
                .await?;
            let visible = published && row.ends_at > now;
            if row.state == State::Active && row.ends_at <= now {
                controls.cancel = false;
            }
            let payment_expired = awaiting_payment && candidate.payment_deadline <= Some(now);
            let payment_ready = payment_buyer
                && awaiting_payment
                && self
                    .authority()
                    .settlement_escrow_ready(&mut tx, &row)
                    .await
                    .map_err(core_error)?;
            let payment = if payment_buyer && !candidate.annulled && !candidate.payment_failed {
                let due = candidate.payment_due.ok_or(Error::Conflict)?;
                let scoped = oteryn_wallet::op_auth::enabled()
                    || super::funding::scoped_payment_required(
                        &mut tx,
                        &row,
                        actor.ok_or(Error::Conflict)?,
                    )
                    .await?;
                let outstanding = awaiting_payment && !payment_expired && due > 0;
                Some(Payment {
                    request: oteryn_core::new_id(),
                    outstanding,
                    applied: candidate.payment_applied.ok_or(Error::Conflict)?,
                    released: candidate.payment_released.ok_or(Error::Conflict)?,
                    payable: outstanding
                        && payment_ready
                        && row.price <= oteryn_wallet::MAX_BALANCE,
                    scoped,
                    due,
                    deadline: candidate
                        .payment_deadline
                        .ok_or(Error::Conflict)?
                        .format(&time::format_description::well_known::Rfc3339)
                        .map_err(|_| Error::Invalid)?,
                })
            } else {
                None
            };
            let failed_buyer = actor.is_some() && actor == candidate.failure_buyer;
            let reversal_buyer = actor.is_some() && actor == candidate.reversal_buyer;
            // An ended auction stays readable only while its escrow evidence is valid.
            let closing_leader = published
                && actor.is_some()
                && row.leader == actor
                && row.state == State::Active
                && row.ends_at <= now;
            let buyer = if payment_buyer || failed_buyer || reversal_buyer || closing_leader {
                true
            } else if let Some(actor) = actor {
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bazaar_settlements WHERE listing_id=$1 AND buyer=$2 UNION ALL SELECT 1 FROM bazaar_authority_gold_sales WHERE listing_id=$1 AND buyer=$2)").bind(row.id).bind(actor).fetch_one(&mut *tx).await?
            } else {
                false
            };
            let can_bid = visible
                && actor.is_some()
                && !owner
                && !candidate.gold_pending
                && (row.currency != Currency::Coins
                    || actor.is_some_and(|actor| {
                        crate::funded_proxy_bid(&row, actor, oteryn_wallet::MAX_BALANCE).is_ok()
                    }));
            if !visible && !owner && !buyer {
                continue;
            }
            let receipt = if failed_buyer {
                Some(ReceiptView {
                    reason: funding_reason(
                        candidate.failure_reason.as_deref().ok_or(Error::Conflict)?,
                    ),
                    amount: candidate.released_amount,
                    deadline: candidate.failed_deadline,
                    recorded: candidate.outcome_at,
                })
            } else if (payment_buyer && candidate.annulled) || reversal_buyer {
                Some(ReceiptView {
                    reason: if candidate.annulled {
                        "reserve-forfeited"
                    } else {
                        "payment-reversed"
                    },
                    amount: candidate.forfeited,
                    deadline: candidate.payment_deadline,
                    recorded: candidate.outcome_at,
                })
            } else {
                None
            };
            let return_progress = if row.kind == Kind::Character
                && (candidate.annulled
                    || (candidate.payment_failed && row.state == State::Cancelled))
            {
                Some(
                    if !matches!(row.state, State::Annulled | State::Cancelled) {
                        "auction-returning"
                    } else if self
                        .latest(&mut tx, row.id, Command::Unlock)
                        .await?
                        .is_some_and(|(_, receipt)| receipt.committed)
                    {
                        "character-returned"
                    } else {
                        "unlock-pending"
                    },
                )
            } else {
                None
            };
            let finalizing = completed
                && row.kind == Kind::Character
                && !self
                    .latest(&mut tx, row.id, Command::Unlock)
                    .await?
                    .is_some_and(|(_, receipt)| receipt.committed);
            let sale: Option<SaleAmounts> = if completed && !finalizing && (owner || buyer) {
                sqlx::query_as(
                    "SELECT id, amount AS gross, commission, seller_net FROM bazaar_settlements
                     WHERE listing_id=$1 AND seller=$2 AND $4 IN (buyer,seller) AND currency=$3 AND completed_at IS NOT NULL
                         AND ($3='coins' OR NOT EXISTS (
                             SELECT FROM bazaar_authority_gold_sales WHERE listing_id=$1
                         ))
                     UNION ALL
                     SELECT id, gross_amount AS gross, fee_amount AS commission, seller_amount AS seller_net
                     FROM bazaar_authority_gold_sales
                     WHERE listing_id=$1 AND seller=$2 AND $4 IN (buyer,seller) AND $3='gold' AND completed_at IS NOT NULL",
                )
                .bind(row.id)
                .bind(row.owner)
                .bind(row.currency)
                .bind(actor)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            let mut snapshot = None;
            let mut publication = None;
            let (quantity, unusual_price) =
                if row.kind == Kind::Item && candidate.publication_consent.is_some() {
                    item_pricing(&mut tx, &row).await?
                } else {
                    (0, false)
                };
            let name = if visible && row.kind == Kind::Character {
                use crate::characters::CharacterEvidence;
                let approved = self
                    .authority()
                    .approved(&mut tx, &row)
                    .await
                    .map_err(core_error)?
                    .ok_or(Error::Unavailable)?;
                let name = approved.name.clone();
                snapshot = Some(approved);
                name
            } else if visible {
                use crate::items::ItemAuthority;
                let approved = self
                    .authority()
                    .publication(&mut tx, &row)
                    .await
                    .map_err(core_error)?
                    .ok_or(Error::Unavailable)?;
                let name = approved.name.clone();
                publication = Some(approved);
                name
            } else {
                translated(
                    lang,
                    if row.kind == Kind::Character {
                        "character"
                    } else {
                        "item"
                    },
                )
            };
            let bid_reserve = if self.config.coin_maturity
                && listing.is_some()
                && (visible || payment_ready)
                && row.currency == Currency::Coins
                && row.leader.is_some()
                && row.leader == actor
            {
                sqlx::query_scalar(
                    "SELECT amount FROM bazaar_coin_holds
                     WHERE id=$1 AND account_id=$2 AND NOT completed AND settlement_id IS NULL",
                )
                .bind(row.reservation)
                .bind(actor)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            let proceeds = if let Some(receipt) = &sale
                && row.currency == Currency::Coins
            {
                seller_proceeds(&mut tx, receipt.id, row.owner).await?
            } else {
                None
            };
            let state = match row.state {
                _ if finalizing => "finalizing",
                _ if candidate.annulled => "annulled",
                State::Active | State::Draft if cancelling || candidate.payment_failed => {
                    "returning"
                }
                State::Active if payment_expired => "payment_expired",
                State::Active if awaiting_payment => "awaiting_payment",
                State::Active if row.ends_at <= now => "closing",
                State::Active if !visible || candidate.gold_pending => "checking",
                State::Active => "active",
                State::Draft => "draft",
                State::Cancelled => "cancelled",
                State::Completed => "completed",
                State::Expired => "expired",
                State::Annulled => "annulled",
                State::Matched => "matched",
                State::AwaitingDelivery if candidate.payment_failed => "returning",
                State::AwaitingDelivery => "awaitingdelivery",
            };
            tx.commit().await?;
            cards.push(Card {
                snapshot,
                publication,
                unit: unit_price(row.price, quantity),
                unusual_price,
                quantity,
                ends_at: row.ends_at.to_string(),
                id: row.id,
                name,
                kind: if row.kind == Kind::Character {
                    "character".into()
                } else {
                    "item".into()
                },
                state: state.into(),
                status: auction_status(
                    state,
                    candidate.close_reason.as_deref(),
                    candidate.refusal_code.as_deref(),
                    candidate.payment_failed,
                ),
                price: row.price,
                currency_key: if row.currency == Currency::Gold {
                    "gold"
                } else {
                    "coins"
                },
                owner,
                can_bid,
                controls,
                deposit: if owner && (candidate.deposit_amount > 0 || candidate.deposit_waived) {
                    Some((
                        if candidate.deposit_waived {
                            "deposit-waived"
                        } else if candidate.deposit_refunded {
                            "deposit-refunded"
                        } else if matches!(
                            row.state,
                            State::Cancelled | State::Expired | State::Annulled
                        ) {
                            "deposit-retained"
                        } else {
                            "deposit-charged"
                        }
                        .into(),
                        candidate.deposit_amount,
                    ))
                } else {
                    None
                },
                sign_in: visible && actor.is_none() && !candidate.gold_pending,
                receipt,
                return_progress,
                payment,
                bid_reserve,
                sale,
                // At 10,000 units the charge gives the rate in basis points,
                // independent of rounding on the actual sale.
                commission_bps: row.currency.commission(10_000).map_err(core_error)?,
                proceeds,
            });
        }
        if listing.is_some() && cards.is_empty() {
            return Err(Error::NotFound);
        }
        Ok((cards, next))
    }
}
async fn seller_proceeds(
    db: &mut PgConnection,
    sale: Uuid,
    seller: Uuid,
) -> Result<Option<Proceeds>, Error> {
    // This is the net sale credit by maturity, independent of subsequent spending.
    let rows: Vec<(i64, Option<OffsetDateTime>, i64)> = sqlx::query_as(
        "SELECT s.seller_net,l.matures_at,
                COALESCE(sum(a.net) FILTER (WHERE l.matures_at IS NOT NULL),0)::bigint
         FROM bazaar_settlements s
         LEFT JOIN wallet_bazaar_sale_allocations a ON a.sale_id=s.id
         LEFT JOIN wallet_purchase_lots l ON l.purchase_id=a.seller_lot_id AND l.account_id=s.seller
             AND l.matures_at>statement_timestamp()
         WHERE s.id=$1 AND s.seller=$2 AND s.completed_at IS NOT NULL
             AND s.currency='coins'
         GROUP BY s.seller_net,l.matures_at ORDER BY l.matures_at",
    )
    .bind(sale)
    .bind(seller)
    .fetch_all(db)
    .await?;
    let Some(&(net, _, _)) = rows.first() else {
        return Ok(None);
    };
    let pending_by_maturity: Vec<_> = rows
        .into_iter()
        .filter_map(|(_, date, amount)| date.map(|date| (date, amount)))
        .collect();
    let pending: i64 = pending_by_maturity.iter().map(|(_, amount)| amount).sum();
    if pending > net {
        return Err(Error::Conflict);
    }
    Ok(Some(Proceeds {
        transferable: net - pending,
        pending,
        pending_by_maturity,
    }))
}

enum FundingRequest {
    Deposit(i64),
    Bid { listing: Uuid, maximum: i64 },
    Pay { listing: Uuid },
}

impl Runtime {
    async fn funding_timing(
        &self,
        actor: Uuid,
        request: FundingRequest,
        recovery: Option<OffsetDateTime>,
    ) -> Result<Option<oteryn_wallet::Refusal>, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let amount = match request {
            FundingRequest::Deposit(amount) => Some(amount),
            FundingRequest::Bid { listing, maximum } => {
                let bid: Option<(bool, bool, i64)> = sqlx::query_as(
                    "SELECT l.tibia_funding, (l.kind='item' OR l.mature_coin_funding),
                            COALESCE(h.amount,0)
                     FROM bazaar_listings l LEFT JOIN bazaar_coin_holds h
                         ON h.id=l.id AND h.account_id=$2 AND NOT h.completed
                         AND h.settlement_id IS NULL
                     WHERE l.id=$1 AND l.currency='coins'",
                )
                .bind(listing)
                .bind(actor)
                .fetch_optional(&mut *tx)
                .await?;
                // This is the increase the existing reserve path tried to fund.
                let Some((tibia, mature, held)) = bid else {
                    return Ok(None);
                };
                if !mature {
                    return Ok(None);
                }
                let required = if tibia {
                    maximum / 10 + i64::from(maximum % 10 != 0)
                } else {
                    maximum
                };
                Some(required.saturating_sub(held))
            }
            FundingRequest::Pay { listing } => {
                sqlx::query_scalar(
                    "SELECT p.price-h.amount
                 FROM bazaar_auction_payment_windows p
                 JOIN bazaar_listings l ON l.id=p.listing_id AND l.mature_coin_funding
                 JOIN bazaar_coin_holds h ON h.id=p.reservation AND h.account_id=p.buyer
                     AND h.settlement_id IS NULL AND NOT h.completed
                 WHERE p.listing_id=$1 AND p.buyer=$2",
                )
                .bind(listing)
                .bind(actor)
                .fetch_optional(&mut *tx)
                .await?
            }
        };
        let Some(amount) = amount.filter(|amount| *amount > 0) else {
            return Ok(None);
        };
        let snapshot = oteryn_wallet::view::read_balance(&mut *tx, actor)
            .await
            .map_err(|_| Error::Unavailable)?;
        tx.commit().await?;
        Ok(snapshot.transfer_timing(amount, recovery))
    }

    async fn funding_failure(
        &self,
        lang: &str,
        error: Error,
        actor: Uuid,
        request: FundingRequest,
    ) -> Response {
        use oteryn_wallet::Refusal;
        if matches!(error, Error::Denied | Error::Invalid) {
            let hint = match request {
                FundingRequest::Deposit(_) => "check-listing",
                FundingRequest::Bid { .. } if matches!(error, Error::Invalid) => "raise-bid",
                FundingRequest::Bid { .. } => "check-bid",
                FundingRequest::Pay { .. } => "check-payment",
            };
            return guided_failure(lang, error, hint);
        }
        if !self.config.coin_maturity {
            return failure(lang, error);
        }
        let recovery = match error {
            Error::CoinsPendingMaturity => None,
            Error::OutgoingGuard(Refusal::SensitiveHold { until }) => Some(until),
            _ => return failure(lang, error),
        };
        let timing = self.funding_timing(actor, request, recovery).await;
        let refusal = match timing {
            Ok(Some(refusal)) => refusal,
            _ => match recovery {
                Some(until) => Refusal::SensitiveHold { until },
                None => return failure(lang, error),
            },
        };
        let mut args = fluent_bundle::FluentArgs::new();
        let key = match refusal {
            Refusal::InsufficientFunds => "insufficient-funds",
            Refusal::SensitiveHold { until } => {
                args.set("date", oteryn_wallet::view::utc_date(lang, until));
                "outgoing-hold-deadline"
            }
            Refusal::CoinsPendingMaturity {
                transferable,
                eligible_at,
            } => {
                args.set("transferable", transferable);
                args.set("date", oteryn_wallet::view::utc_date(lang, eligible_at));
                "maturity-deadline"
            }
            _ => return failure(lang, error),
        };
        let mut page = Page::new(lang);
        page.message = translated_args(lang, key, Some(&args));
        answer(page, StatusCode::FORBIDDEN)
    }
}
#[derive(Default, Deserialize)]
struct CatalogueQuery {
    before: Option<String>,
}
impl CatalogueQuery {
    fn cursor(&self) -> Result<Option<(OffsetDateTime, Uuid)>, Error> {
        self.before
            .as_deref()
            .map(|v| {
                let (time, id) = v.split_once(':').ok_or(Error::Invalid)?;
                Ok((
                    OffsetDateTime::from_unix_timestamp_nanos(
                        time.parse().map_err(|_| Error::Invalid)?,
                    )
                    .map_err(|_| Error::Invalid)?,
                    id.parse().map_err(|_| Error::Invalid)?,
                ))
            })
            .transpose()
    }
}
fn invalid_catalogue_cursor(lang: &str) -> Response {
    let mut response = failure(lang, Error::Invalid);
    *response.status_mut() = StatusCode::BAD_REQUEST;
    response
}

async fn index(
    Query(query): Query<CatalogueQuery>,
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let mut page = Page::new(&lang);
    let cursor = match query.cursor() {
        Ok(c) => c,
        Err(_) => return invalid_catalogue_cursor(&lang),
    };
    match runtime
        .cards(&lang, session.account_id().await, None, false, cursor)
        .await
    {
        Ok((cards, next)) => {
            page.csrf = session.existing_csrf_token().await.unwrap_or_default();
            page.cards = cards;
            page.next = next;
        }
        Err(e) => return failure(&lang, e),
    };
    answer(page, StatusCode::OK)
}
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct DiscoveryQuery {
    text: String,
    kind: String,
    currency: String,
    price_min: String,
    price_max: String,
    level_min: String,
    level_max: String,
    world: String,
    with_bids: bool,
    tab: SearchTab,
    sort: SearchSort,
    page: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<String>,
}

impl DiscoveryQuery {
    fn criteria(&self) -> Result<(SearchQuery, Option<DiscoveryCursor>), Error> {
        fn optional(value: &str) -> Option<String> {
            (!value.is_empty()).then(|| value.to_owned())
        }
        fn bound(value: &str) -> Result<Option<i64>, Error> {
            optional(value)
                .map(|value| value.parse().map_err(|_| Error::Invalid))
                .transpose()
        }
        if !matches!(self.tab, SearchTab::Current | SearchTab::Watched)
            || matches!(self.sort, SearchSort::SkillAsc | SearchSort::SkillDesc)
            || (self.after.is_some() && self.page == 0)
        {
            return Err(Error::Invalid);
        }
        let mut facets = std::collections::BTreeMap::new();
        if !self.world.is_empty() {
            let world: Uuid = self.world.parse().map_err(|_| Error::Invalid)?;
            if world.is_nil() {
                return Err(Error::Invalid);
            }
            facets.insert(SearchField::World, world.to_string());
        }
        let query = SearchQuery {
            text: self.text.clone(),
            kind: optional(&self.kind),
            form: Some("auction".into()),
            currency: optional(&self.currency),
            price_min: bound(&self.price_min)?,
            price_max: bound(&self.price_max)?,
            level_min: bound(&self.level_min)?,
            level_max: bound(&self.level_max)?,
            facets,
            with_bids: self.with_bids,
            tab: self.tab,
            sort: self.sort,
            page: self.page,
            ..SearchQuery::default()
        };
        query.validate().map_err(core_error)?;
        let after = self
            .after
            .as_deref()
            .map(|value| DiscoveryCursor::decode(value, self.sort))
            .transpose()?
            .flatten();
        Ok((query, after))
    }

    fn url(&self, lang: &str) -> Result<String, Error> {
        let query = serde_urlencoded::to_string(self).map_err(|_| Error::Invalid)?;
        Ok(format!("/{lang}/bazaar/discovery?{query}"))
    }

    fn saved(query: &SearchQuery) -> Option<Self> {
        let input = Self {
            text: query.text.clone(),
            kind: query.kind.clone().unwrap_or_default(),
            currency: query.currency.clone().unwrap_or_default(),
            price_min: query.price_min.map(|v| v.to_string()).unwrap_or_default(),
            price_max: query.price_max.map(|v| v.to_string()).unwrap_or_default(),
            level_min: query.level_min.map(|v| v.to_string()).unwrap_or_default(),
            level_max: query.level_max.map(|v| v.to_string()).unwrap_or_default(),
            world: query
                .facets
                .get(&SearchField::World)
                .cloned()
                .unwrap_or_default(),
            with_bids: query.with_bids,
            tab: query.tab,
            sort: query.sort,
            page: 0,
            after: None,
        };
        let mut normalized = query.clone();
        normalized.page = 0;
        if normalized.form.is_none() {
            normalized.form = Some("auction".into());
        }
        (input.criteria().ok()?.0 == normalized).then_some(input)
    }
}

#[derive(Template)]
#[template(path = "bazaar/discovery.html", config = "src/characters/askama.toml")]
struct DiscoveryPage<'a> {
    lang: &'a str,
    criteria: DiscoveryQuery,
    current_url: String,
    toggle_tab_url: String,
    previous: Option<String>,
    next: Option<String>,
    csrf: Option<String>,
    listings: Vec<(SearchListing, Option<String>, bool)>,
    saved: Vec<(String, Option<String>)>,
}

impl DiscoveryPage<'_> {
    fn text(&self, key: &str) -> String {
        translated(self.lang, key)
    }
}

impl Runtime {
    fn discovery(&self) -> Result<BazaarSearch<PlatformAccounts, DiscoveryProjection<'_>>, Error> {
        self.config.current()?;
        self.authority().enabled()?;
        // This router is mounted only for the explicitly enabled PLAT3 runtime.
        Ok(BazaarSearch::new(
            self.pool.clone(),
            PlatformAccounts {
                enabled: true,
                session_hash: None,
            },
            DiscoveryProjection(self.authority()),
            SearchFlags {
                public_listings_enabled: true,
                account_features_enabled: true,
                gold_enabled: true,
            },
        ))
    }
}

struct DiscoveryProjection<'a>(&'a Authority);

const DISCOVERY_BATCH: usize = PAGE_SIZE + 1;

struct DiscoveryPageRows {
    listings: Vec<(SearchListing, Option<String>, bool)>,
    next: Option<DiscoveryCursor>,
}

impl BazaarSearch<PlatformAccounts, DiscoveryProjection<'_>> {
    async fn discovery_page(
        &self,
        actor: Option<Uuid>,
        query: &SearchQuery,
        after: Option<DiscoveryCursor>,
    ) -> Result<DiscoveryPageRows, crate::Error> {
        let mut tx = self.begin_search(actor, query).await?;
        let result = self
            .projection
            .page(&mut tx, actor, query, after)
            .await
            .map_err(discovery_error)?;
        tx.commit().await?;
        Ok(result)
    }
}

#[derive(sqlx::FromRow)]
struct DiscoveryRow {
    #[sqlx(flatten)]
    candidate: Candidate,
    search_level: Option<i64>,
}

#[derive(Clone, Copy)]
enum DiscoveryKey {
    Timestamp(OffsetDateTime),
    Number(i64),
}

#[derive(Clone, Copy)]
struct DiscoveryCursor {
    id: Uuid,
    ends_at: OffsetDateTime,
    key: DiscoveryKey,
}

impl DiscoveryCursor {
    fn from_row(row: &DiscoveryRow, sort: SearchSort) -> Result<Self, Error> {
        let candidate = &row.candidate;
        let key = match sort {
            SearchSort::Ending | SearchSort::EndingDesc => {
                DiscoveryKey::Timestamp(candidate.ends_at)
            }
            SearchSort::Newest | SearchSort::Oldest => {
                DiscoveryKey::Timestamp(candidate.created_at)
            }
            SearchSort::PriceAsc | SearchSort::PriceDesc => DiscoveryKey::Number(candidate.price),
            SearchSort::LevelAsc | SearchSort::LevelDesc => {
                DiscoveryKey::Number(row.search_level.ok_or(Error::Invalid)?)
            }
            SearchSort::SkillAsc | SearchSort::SkillDesc => return Err(Error::Invalid),
        };
        Ok(Self {
            id: candidate.id,
            ends_at: candidate.ends_at,
            key,
        })
    }

    fn encode(self) -> String {
        let key = match self.key {
            DiscoveryKey::Timestamp(timestamp) => timestamp.unix_timestamp_nanos(),
            DiscoveryKey::Number(number) => i128::from(number),
        };
        format!("{},{},{key}", self.id, self.ends_at.unix_timestamp_nanos())
    }

    fn decode(value: &str, sort: SearchSort) -> Result<Option<Self>, Error> {
        fn timestamp(value: &str) -> Result<OffsetDateTime, Error> {
            OffsetDateTime::from_unix_timestamp_nanos(value.parse().map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)
        }
        let mut fields = value.splitn(3, ',');
        let id: Uuid = fields
            .next()
            .ok_or(Error::Invalid)?
            .parse()
            .map_err(|_| Error::Invalid)?;
        if id.is_nil() {
            return Err(Error::Invalid);
        }
        let Some(ends_at) = fields.next() else {
            // Old links contain just the listing ID and can use their page number.
            return Ok(None);
        };
        let ends_at = timestamp(ends_at)?;
        let value = fields.next().ok_or(Error::Invalid)?;
        let key = match sort {
            SearchSort::Ending | SearchSort::EndingDesc if timestamp(value)? == ends_at => {
                DiscoveryKey::Timestamp(ends_at)
            }
            SearchSort::Newest | SearchSort::Oldest => DiscoveryKey::Timestamp(timestamp(value)?),
            SearchSort::PriceAsc
            | SearchSort::PriceDesc
            | SearchSort::LevelAsc
            | SearchSort::LevelDesc => {
                DiscoveryKey::Number(value.parse().map_err(|_| Error::Invalid)?)
            }
            _ => return Err(Error::Invalid),
        };
        Ok(Some(Self { id, ends_at, key }))
    }
}

impl DiscoveryProjection<'_> {
    async fn watermark(
        &self,
        db: &mut PgConnection,
    ) -> Result<Option<(OffsetDateTime, OffsetDateTime)>, Error> {
        if !self.0.fresh(db).await? {
            return Ok(None);
        }
        let Some(watermark) = self.0.projection(db, "WATERMARK", Uuid::nil()).await? else {
            return Ok(None);
        };
        let timestamp = |key| {
            let seconds = i64::try_from(number(&watermark, key)?).map_err(|_| Error::Invalid)?;
            OffsetDateTime::from_unix_timestamp(seconds).map_err(|_| Error::Invalid)
        };
        Ok(Some((
            timestamp("complete_through")?,
            timestamp("observed_at")?,
        )))
    }

    async fn page(
        &self,
        db: &mut PgConnection,
        actor: Option<Uuid>,
        query: &SearchQuery,
        mut after: Option<DiscoveryCursor>,
    ) -> Result<DiscoveryPageRows, Error> {
        let mut page = DiscoveryPageRows {
            listings: Vec::with_capacity(PAGE_SIZE),
            next: None,
        };
        let Some(watermark) = self.watermark(db).await? else {
            return Ok(page);
        };
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *db)
            .await?;
        let watched_by = if query.tab == SearchTab::Watched {
            Some(actor.ok_or(Error::Denied)?)
        } else {
            None
        };
        let boundary_listing = after.map(|cursor| cursor.id);
        let mut last = None;
        let mut skip = if after.is_some() {
            0
        } else {
            query.page as usize * PAGE_SIZE
        };
        loop {
            let rows = self.rows(db, query, watched_by, None, after, as_of).await?;
            let exhausted = rows.len() < DISCOVERY_BATCH;
            for row in &rows {
                // A bid can move the previous page's last listing past its own cursor.
                if Some(row.candidate.id) == boundary_listing {
                    continue;
                }
                // SQL provides an ordered shortlist. Only current publication
                // proof can make a row count toward the page or the lookahead.
                let Some(candidate) = self.approved(db, &row.candidate, watermark).await? else {
                    continue;
                };
                if !candidate.visible(as_of) || !matches_query(&candidate.listing, query) {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                } else if page.listings.len() == PAGE_SIZE {
                    page.next = last;
                    return Ok(page);
                } else {
                    let (unit, warning) = if row.candidate.kind == Kind::Item {
                        let (quantity, warning) = item_pricing(db, &row.candidate.row).await?;
                        (unit_price(row.candidate.price, quantity), warning)
                    } else {
                        (None, false)
                    };
                    page.listings.push((candidate.listing, unit, warning));
                    if page.listings.len() == PAGE_SIZE {
                        last = Some(DiscoveryCursor::from_row(row, query.sort)?);
                    }
                }
            }
            if exhausted {
                return Ok(page);
            }
            after = rows
                .last()
                .map(|row| DiscoveryCursor::from_row(row, query.sort))
                .transpose()?;
        }
    }

    async fn rows(
        &self,
        db: &mut PgConnection,
        query: &SearchQuery,
        watched_by: Option<Uuid>,
        listing: Option<Uuid>,
        after: Option<DiscoveryCursor>,
        as_of: OffsetDateTime,
    ) -> Result<Vec<DiscoveryRow>, Error> {
        let mut sql = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT l.*, ");
        let text = query.text.trim();
        let by_level = matches!(query.sort, SearchSort::LevelAsc | SearchSort::LevelDesc);
        let needs_level = by_level || query.level_min.is_some() || query.level_max.is_some();
        let needs_name = !text.is_empty() && text.is_ascii();
        let world = query.facets.get(&SearchField::World);
        sql.push(if needs_level {
            "snapshot.level"
        } else {
            "NULL::bigint"
        })
        .push(" AS search_level FROM ");
        if let Some(actor) = watched_by {
            sql.push("bazaar_watches w JOIN bazaar_discovery_auctions l ON l.id=w.listing_id AND w.account=")
                .push_bind(actor);
        } else {
            sql.push("bazaar_discovery_auctions l");
        }
        sql.push(
            " JOIN bazaar_game_projections p ON p.kind='STATUS' AND p.subject=l.id
                   AND p.source_authority=",
        )
        .push_bind(&self.0.config.projection_authority)
        .push(" AND p.projection_epoch=")
        .push_bind(self.0.fence.projection_epoch.to_string())
        .push("::text::numeric");
        if needs_name {
            sql.push(" LEFT JOIN bazaar_item_details item ON l.kind='item' AND item.id=l.id");
        }
        if needs_name || needs_level || world.is_some() {
            // Use the same latest committed lock as the character proof.
            sql.push(" LEFT JOIN LATERAL (
                    SELECT CASE WHEN r.receipt IS JSON OBJECT THEN r.receipt::jsonb #>
                        '{result_data,signed_snapshot,snapshot}' END AS data
                    FROM bazaar_game_outbox o JOIN bazaar_authority_receipts r USING(operation_id)
                    WHERE o.listing_id=l.id AND l.kind='character' AND o.command='LockBazaarCharacter'
                      AND r.outcome='COMMITTED'
                      AND r.recovery_generation=")
                .push_bind(self.0.fence.recovery_generation.to_string())
                .push("::text::numeric ORDER BY o.source_revision DESC LIMIT 1
                ) evidence ON true");
        }
        if needs_level {
            sql.push(
                " CROSS JOIN LATERAL (
                SELECT CASE WHEN evidence.data->>'level' ~ '^[0-9]{1,19}$' THEN
                    CASE WHEN (evidence.data->>'level')::numeric <= 9223372036854775807
                         THEN (evidence.data->>'level')::bigint END
                    END AS level
                ) snapshot",
            );
        }
        sql.push(" WHERE l.ends_at>").push_bind(as_of)
            .push(" AND CASE WHEN p.canonical_body IS JSON OBJECT THEN
                        p.canonical_body::jsonb->>'state'=CASE l.kind
                            WHEN 'item' THEN 'ESCROWED' ELSE 'locked' END
                        ELSE false END
                    AND NOT EXISTS (SELECT FROM bazaar_game_quarantine q
                        WHERE q.source_authority=p.source_authority AND q.kind=p.kind AND q.subject=p.subject)");
        if let Some(id) = listing {
            sql.push(" AND l.id=").push_bind(id);
        }
        if let Some(kind) = &query.kind {
            sql.push(" AND l.kind=").push_bind(if kind == "item" {
                Kind::Item
            } else {
                Kind::Character
            });
        }
        if let Some(currency) = &query.currency {
            sql.push(" AND l.currency=")
                .push_bind(if currency == "coins" {
                    Currency::Coins
                } else {
                    Currency::Gold
                });
        }
        if let Some(min) = query.price_min {
            sql.push(" AND l.price>=").push_bind(min);
        }
        if let Some(max) = query.price_max {
            sql.push(" AND l.price<=").push_bind(max);
        }
        if query.with_bids {
            sql.push(" AND l.leader IS NOT NULL");
        }
        if let Some(world) = world {
            sql.push(" AND evidence.data->>'world_id'=")
                .push_bind(world);
        }
        if needs_name {
            // Leave Unicode matching to the Rust matcher to preserve its case folding.
            sql.push(
                " AND (octet_length(coalesce(item.definition_key,evidence.data->>'name'))
                            <> length(coalesce(item.definition_key,evidence.data->>'name'))
                            OR strpos(lower(coalesce(item.definition_key,evidence.data->>'name')
                                          COLLATE \"C\"),",
            )
            .push_bind(text.to_ascii_lowercase())
            .push(")>0)");
        }
        if by_level {
            sql.push(" AND snapshot.level IS NOT NULL");
        }
        if let Some(min) = query.level_min {
            sql.push(" AND snapshot.level>=").push_bind(min);
        }
        if let Some(max) = query.level_max {
            sql.push(" AND snapshot.level<=").push_bind(max);
        }

        let (key, descending) = match query.sort {
            SearchSort::Ending => ("l.ends_at", false),
            SearchSort::EndingDesc => ("l.ends_at", true),
            SearchSort::Newest => ("l.created_at", true),
            SearchSort::Oldest => ("l.created_at", false),
            SearchSort::PriceAsc => ("l.price", false),
            SearchSort::PriceDesc => ("l.price", true),
            SearchSort::LevelAsc => ("snapshot.level", false),
            SearchSort::LevelDesc => ("snapshot.level", true),
            SearchSort::SkillAsc | SearchSort::SkillDesc => return Err(Error::Invalid),
        };
        if let Some(cursor) = after {
            // In ascending order use a row comparison so PostgreSQL can seek
            // through the matching btree. Reverse only the primary sort key.
            if descending {
                sql.push(" AND (").push(key).push("<");
                bind_discovery_key(&mut sql, cursor.key);
                sql.push(" OR (").push(key).push("=");
                bind_discovery_key(&mut sql, cursor.key);
                sql.push(" AND (l.ends_at,l.id)>(")
                    .push_bind(cursor.ends_at)
                    .push(",")
                    .push_bind(cursor.id)
                    .push(")))");
            } else if key == "l.ends_at" {
                sql.push(" AND (l.ends_at,l.id)>(")
                    .push_bind(cursor.ends_at)
                    .push(",")
                    .push_bind(cursor.id)
                    .push(")");
            } else {
                sql.push(" AND (").push(key).push(",l.ends_at,l.id)>(");
                bind_discovery_key(&mut sql, cursor.key);
                sql.push(",")
                    .push_bind(cursor.ends_at)
                    .push(",")
                    .push_bind(cursor.id)
                    .push(")");
            }
        }
        sql.push(" ORDER BY ")
            .push(key)
            .push(if descending { " DESC" } else { " ASC" });
        if key != "l.ends_at" {
            sql.push(",l.ends_at");
        }
        sql.push(",l.id LIMIT ").push_bind(if listing.is_some() {
            1
        } else {
            DISCOVERY_BATCH as i64
        });
        Ok(sql.build_query_as().fetch_all(db).await?)
    }

    async fn approved(
        &self,
        db: &mut PgConnection,
        candidate: &Candidate,
        (complete_through, observed_at): (OffsetDateTime, OffsetDateTime),
    ) -> Result<Option<SearchCandidate>, Error> {
        use crate::{characters::CharacterEvidence, items::ItemAuthority};

        let row = &candidate.row;
        let mut facets = std::collections::BTreeMap::new();
        let (kind, name, level) = match row.kind {
            Kind::Character => {
                let Some(snapshot) = self.0.approved(db, row).await.map_err(core_error)? else {
                    return Ok(None);
                };
                facets.insert(SearchField::World, vec![snapshot.world]);
                (
                    "character",
                    snapshot.name,
                    i64::try_from(snapshot.level).ok(),
                )
            }
            Kind::Item => {
                let Some(publication) = self.0.publication(db, row).await.map_err(core_error)?
                else {
                    return Ok(None);
                };
                ("item", publication.name, None)
            }
        };
        Ok(Some(SearchCandidate {
            listing: SearchListing {
                id: row.id,
                name,
                kind: kind.into(),
                form: "auction".into(),
                currency: match row.currency {
                    Currency::Coins => "coins",
                    Currency::Gold => "gold",
                }
                .into(),
                price: Some(row.price),
                level,
                achievement_points: None,
                skills: Default::default(),
                facets,
                has_bids: row.leader.is_some(),
                rare_name: None,
                created_at: candidate.created_at,
                ends_at: row.ends_at,
                ended: false,
                sale_price: None,
            },
            publication_authorized: true,
            privacy_current: true,
            clock_safe: true,
            projection_epoch: self.0.fence.projection_epoch,
            highest_epoch: self.0.fence.projection_epoch,
            complete_through,
            observed_at,
            mine: false,
            my_bid: false,
        }))
    }
}

fn bind_discovery_key(sql: &mut sqlx::QueryBuilder<sqlx::Postgres>, key: DiscoveryKey) {
    match key {
        DiscoveryKey::Timestamp(timestamp) => sql.push_bind(timestamp),
        DiscoveryKey::Number(number) => sql.push_bind(number),
    };
}

impl crate::stats::StatsSource for Runtime {
    async fn read(&self) -> Result<Option<crate::stats::StatsProjection>, crate::Error> {
        // The live listing authority does not authorize public settled-sale cohorts.
        crate::stats::UnavailableStatsSource.read().await
    }

    async fn read_characters(
        &self,
        left: Uuid,
        right: Uuid,
    ) -> Result<Option<crate::stats::StatsProjection>, crate::Error> {
        use crate::characters::CharacterEvidence;
        use crate::stats::{StatsCharacter, StatsProjection, StatsSkill};

        let search = self.discovery().map_err(discovery_error)?;
        let query = SearchQuery::default();
        let mut tx = search.begin_search(None, &query).await?;
        let Some((complete_through, _)) = search
            .projection
            .watermark(&mut tx)
            .await
            .map_err(discovery_error)?
        else {
            return Ok(None);
        };
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        let mut characters = Vec::with_capacity(2);
        for id in [left, right] {
            let rows = search
                .projection
                .rows(&mut tx, &query, None, Some(id), None, as_of)
                .await
                .map_err(discovery_error)?;
            let Some(candidate) = rows
                .first()
                .filter(|row| row.candidate.row.kind == Kind::Character)
            else {
                continue;
            };
            let Some(snapshot) = self
                .authority()
                .approved(&mut tx, &candidate.candidate.row)
                .await?
            else {
                continue;
            };
            let mut skills = std::collections::BTreeMap::new();
            for skill in snapshot.skills {
                let key = match skill.key.as_str() {
                    "fist" => StatsSkill::Fist,
                    "club" => StatsSkill::Club,
                    "sword" => StatsSkill::Sword,
                    "axe" => StatsSkill::Axe,
                    "distance" => StatsSkill::Distance,
                    "shielding" => StatsSkill::Shielding,
                    "fishing" => StatsSkill::Fishing,
                    "magic" => StatsSkill::Magic,
                    _ => continue,
                };
                skills.insert(
                    key,
                    skill.level.try_into().map_err(|_| crate::Error::Denied)?,
                );
            }
            characters.push(StatsCharacter {
                listing: id,
                world: snapshot.world.parse().map_err(|_| crate::Error::Denied)?,
                vocation: snapshot.vocation,
                level: snapshot
                    .level
                    .try_into()
                    .map_err(|_| crate::Error::Denied)?,
                skills: Some(skills),
            });
        }
        if !self
            .authority()
            .fresh(&mut tx)
            .await
            .map_err(discovery_error)?
        {
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(StatsProjection {
            observed_at: complete_through,
            valid_until: complete_through + Duration::seconds(29),
            observations: Vec::new(),
            characters,
        }))
    }
}

impl DiscoveryProjection<'_> {
    async fn current_candidate(
        &self,
        db: &mut PgConnection,
        listing: Uuid,
        as_of: OffsetDateTime,
    ) -> Result<Option<SearchCandidate>, crate::Error> {
        let Some(watermark) = self.watermark(db).await.map_err(discovery_error)? else {
            return Ok(None);
        };
        let rows = self
            .rows(
                db,
                &SearchQuery::default(),
                None,
                Some(listing),
                None,
                as_of,
            )
            .await
            .map_err(discovery_error)?;
        match rows.first() {
            Some(row) => self
                .approved(db, &row.candidate, watermark)
                .await
                .map_err(discovery_error),
            None => Ok(None),
        }
    }
}

impl WatchProjection for DiscoveryProjection<'_> {
    async fn current_watch_candidate(
        &self,
        db: &mut PgConnection,
        _actor: Uuid,
        listing: Uuid,
    ) -> Result<Option<SearchCandidate>, crate::Error> {
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *db)
            .await?;
        self.current_candidate(db, listing, as_of).await
    }
}

/// Public seller facts for the profile page. Character privacy comes from the
/// serve-time profile authority; ownership, consent and freshness are then
/// re-proven in the caller's transaction. Anything unproven returns `None`.
#[derive(Clone)]
pub(crate) struct SellerViews {
    runtime: Runtime,
    characters: Option<CharacterAuthority>,
}

impl crate::moderation::PublicViews for SellerViews {
    async fn resolve(
        &self,
        public: Uuid,
    ) -> Result<Option<crate::moderation::PublicSeller>, crate::Error> {
        let Some(characters) = &self.characters else {
            return Ok(None);
        };
        // Every read below takes its own pool connection and releases it
        // before the next one.
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&self.runtime.pool)
                .await?;
        let accounts: Vec<Uuid> = sqlx::query_scalar(
            "SELECT c.account_id FROM account_characters c
             JOIN character_profiles p ON p.account_id=c.account_id AND p.character_id=c.character_id
             JOIN accounts a ON a.id=c.account_id
             WHERE c.character_id=$1 AND p.is_main_character AND a.status='active'
             ORDER BY c.account_id LIMIT 8",
        )
        .bind(public)
        .fetch_all(&self.runtime.pool)
        .await?;
        for account in accounts {
            if characters.service.main_character(account, now).await != Some(public) {
                continue;
            }
            // An unavailable or ambiguous answer reads the same as a hidden one.
            let Ok(Some(privacy)) = characters.current(public, now).await else {
                return Ok(None);
            };
            return Ok((!privacy.hidden && privacy.show_account).then_some(
                crate::moderation::PublicSeller {
                    account,
                    character: public,
                },
            ));
        }
        Ok(None)
    }

    async fn seller(
        &self,
        db: &mut PgConnection,
        seller: crate::moderation::PublicSeller,
        only: Option<Uuid>,
    ) -> Result<Option<crate::moderation::SellerProfile>, crate::Error> {
        self.runtime.config.current().map_err(discovery_error)?;
        // The account row is already locked; the feed comes before the snapshot,
        // as in listing creation.
        sqlx::query("SELECT id FROM account_character_feed WHERE id=1 FOR SHARE")
            .fetch_optional(&mut *db)
            .await?;
        let identity: Option<(String, String)> = sqlx::query_as(
            "SELECT c.name,to_char(a.created_at AT TIME ZONE 'UTC','YYYY-MM-DD')
             FROM accounts a
             JOIN account_characters c ON c.account_id=a.id
             JOIN character_profiles p ON p.account_id=a.id AND p.character_id=c.character_id
             JOIN account_character_snapshots s ON s.account_id=a.id
             JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=s.projection_epoch
             WHERE a.id=$1 AND c.character_id=$2 AND a.status='active'
               AND a.email_verified_at IS NOT NULL AND a.public_account_association
               AND NOT a.character_profiles_hidden
               AND p.is_main_character AND NOT p.hidden AND p.show_account
               AND NOT s.invalid AND s.projection_epoch=$3
               AND f.watermark_epoch=f.highest_epoch AND f.source_authority=s.source_authority
               AND f.observed_at<=floor(extract(epoch FROM clock_timestamp()))+1
               AND f.complete_through>=floor(extract(epoch FROM clock_timestamp()))-29
             FOR SHARE OF c,p,s,f",
        )
        .bind(seller.account)
        .bind(seller.character)
        .bind(self.runtime.config.fence.projection_epoch.to_string())
        .fetch_optional(&mut *db)
        .await?;
        let Some((character_name, joined)) = identity else {
            return Ok(None);
        };
        match self.runtime.authority().lock(db).await {
            Ok(()) => {}
            Err(Error::Database(e)) => return Err(crate::Error::Database(e)),
            Err(_) => return Ok(None),
        }
        // The listed character needs the same consent as the main one; an
        // unknown listed character or a missing preference stays unlisted.
        const LIMIT: usize = 50;
        let mut after: Option<(OffsetDateTime, Uuid)> = None;
        let mut listings = Vec::new();
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *db)
            .await?;
        let discovery = DiscoveryProjection(self.runtime.authority());
        'pages: loop {
            let rows: Vec<(OffsetDateTime, Uuid)> = sqlx::query_as(
                "SELECT l.ends_at,l.id FROM bazaar_discovery_auctions l
                 JOIN bazaar_authority_assets a ON a.listing_id=l.id
                 JOIN character_profiles p ON p.account_id=l.owner AND p.character_id=a.seller_character_id
                 WHERE l.owner=$1 AND l.ends_at>$2 AND NOT p.hidden AND p.show_account
                   AND ($3::timestamptz IS NULL OR (l.ends_at,l.id)>($3,$4))
                   AND NOT (l.kind='item' AND bazaar_item_restricted(l.id,l.price))
                 ORDER BY l.ends_at,l.id LIMIT 50",
            )
            .bind(seller.account).bind(as_of)
            .bind(after.map(|row| row.0)).bind(after.map(|row| row.1))
            .fetch_all(&mut *db).await?;
            let exhausted = rows.len() < LIMIT;
            after = rows.last().copied();
            for (_, id) in rows {
                if let Some(candidate) = discovery
                    .current_candidate(db, id, as_of)
                    .await?
                    .filter(|candidate| candidate.visible(as_of))
                {
                    listings.push(crate::moderation::PublicListing {
                        id,
                        title: candidate.listing.name,
                        featured: false,
                    });
                    if listings.len() == LIMIT || only == Some(id) {
                        break 'pages;
                    }
                }
            }
            if exhausted {
                break;
            }
        }
        if let Some(id) = only {
            listings.retain(|listing| listing.id == id);
        }
        Ok(Some(crate::moderation::SellerProfile {
            character_name,
            joined,
            completed_transactions: 0,
            listings,
        }))
    }

    async fn listing_visible(
        &self,
        db: &mut PgConnection,
        listing: Uuid,
    ) -> Result<bool, crate::Error> {
        crate::moderation::PublicViews::listing_visible(&self.runtime, db, listing).await
    }
}

impl crate::moderation::PublicViews for Runtime {
    async fn resolve(
        &self,
        public: Uuid,
    ) -> Result<Option<crate::moderation::PublicSeller>, crate::Error> {
        crate::moderation::PublicViews::resolve(&crate::moderation::PendingIntegration, public)
            .await
    }

    async fn seller(
        &self,
        db: &mut PgConnection,
        seller: crate::moderation::PublicSeller,
        only: Option<Uuid>,
    ) -> Result<Option<crate::moderation::SellerProfile>, crate::Error> {
        crate::moderation::PublicViews::seller(
            &crate::moderation::PendingIntegration,
            db,
            seller,
            only,
        )
        .await
    }

    async fn listing_visible(
        &self,
        db: &mut PgConnection,
        listing: Uuid,
    ) -> Result<bool, crate::Error> {
        self.config.current().map_err(discovery_error)?;
        let as_of = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *db)
            .await?;
        Ok(DiscoveryProjection(self.authority())
            .current_candidate(db, listing, as_of)
            .await?
            .is_some_and(|candidate| candidate.visible(as_of)))
    }
}

fn discovery_error(e: Error) -> crate::Error {
    match e {
        Error::Database(e) => crate::Error::Database(e),
        _ => crate::Error::Disabled,
    }
}

async fn discover(
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    Query(input): Query<DiscoveryQuery>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    match render_discovery(&runtime, &session, &lang, input).await {
        Ok(body) => ([(header::CACHE_CONTROL, "no-store, private")], Html(body)).into_response(),
        Err(e) => failure(&lang, e),
    }
}

async fn render_discovery(
    runtime: &Runtime,
    session: &BrowserSession,
    lang: &str,
    input: DiscoveryQuery,
) -> Result<String, Error> {
    let (query, after) = input.criteria()?;
    let actor = session.account_id().await;
    let search = runtime.discovery()?;
    let mut saved = Vec::new();
    let csrf = if let Some(actor) = actor {
        for (name, query) in search.saved(actor).await.map_err(core_error)? {
            let url = DiscoveryQuery::saved(&query)
                .map(|q| q.url(lang))
                .transpose()?;
            saved.push((name, url));
        }
        Some(session.csrf_token().await?)
    } else {
        None
    };
    // Bound total scan time while the authority issuer lock is held.
    let results = tokio::time::timeout(
        Duration::seconds(2).unsigned_abs(),
        search.discovery_page(actor, &query, after),
    )
    .await
    .map_err(|_| Error::Unavailable)?
    .map_err(core_error)?;
    let current_url = input.url(lang)?;
    let toggle_tab_url = DiscoveryQuery {
        tab: if input.tab == SearchTab::Watched {
            SearchTab::Current
        } else {
            SearchTab::Watched
        },
        page: 0,
        after: None,
        ..input.clone()
    }
    .url(lang)?;
    let page_url = |page, after| {
        DiscoveryQuery {
            page,
            after,
            ..input.clone()
        }
        .url(lang)
    };
    let previous = input
        .page
        .checked_sub(1)
        .map(|page| page_url(page, None))
        .transpose()?;
    let next = results
        .next
        .filter(|_| input.page < 10_000)
        .map(|cursor| page_url(input.page + 1, Some(cursor.encode())))
        .transpose()?;
    DiscoveryPage {
        lang,
        criteria: input,
        current_url,
        toggle_tab_url,
        previous,
        next,
        csrf,
        listings: results.listings,
        saved,
    }
    .render()
    .map_err(|_| Error::Unavailable)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PreferenceAction {
    Watch,
    Unwatch,
    Save,
    Delete,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    action: PreferenceAction,
    listing: Option<Uuid>,
    name: Option<String>,
    #[serde(rename = "_csrf")]
    _csrf: Option<String>,
}

async fn set_preference(
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
    Query(input): Query<DiscoveryQuery>,
    BrowserForm(preference): BrowserForm<Preference>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    match apply_preference(&runtime, actor, &lang, input, preference, &session).await {
        Ok(url) => (
            [(header::CACHE_CONTROL, "no-store, private")],
            Redirect::to(&url),
        )
            .into_response(),
        Err(e) => failure(&lang, e),
    }
}

async fn apply_preference(
    runtime: &Runtime,
    actor: Uuid,
    lang: &str,
    input: DiscoveryQuery,
    preference: Preference,
    session: &BrowserSession,
) -> Result<String, Error> {
    let (mut query, _) = input.criteria()?;
    let url = input.url(lang)?;
    let search = runtime.discovery()?;
    match (preference.action, preference.listing, preference.name) {
        (action @ (PreferenceAction::Watch | PreferenceAction::Unwatch), Some(id), None) => {
            tokio::time::timeout(
                Duration::seconds(2).unsigned_abs(),
                search.watch_with_session(
                    actor,
                    id,
                    matches!(action, PreferenceAction::Watch),
                    Some(session),
                ),
            )
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(core_error)?;
        }
        (PreferenceAction::Save, None, Some(name)) => {
            query.page = 0;
            search
                .save_with_session(actor, &name, &query, Some(session))
                .await
                .map_err(core_error)?;
        }
        (PreferenceAction::Delete, None, Some(name)) => {
            search
                .delete_saved_with_session(actor, &name, Some(session))
                .await
                .map_err(core_error)?;
        }
        _ => return Err(Error::Invalid),
    }
    Ok(url)
}

async fn own(
    Query(query): Query<CatalogueQuery>,
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    let mut page = Page::new(&lang);
    let cursor = match query.cursor() {
        Ok(c) => c,
        Err(_) => return invalid_catalogue_cursor(&lang),
    };
    match runtime.cards(&lang, Some(actor), None, true, cursor).await {
        Ok((cards, next)) => {
            page.csrf = session.existing_csrf_token().await.unwrap_or_default();
            page.cards = cards;
            page.next = next;
        }
        Err(e) => return failure(&lang, e),
    };
    answer(page, StatusCode::OK)
}
async fn detail(
    HttpState(runtime): HttpState<Runtime>,
    Path((lang, id)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    Extension(reporting): Extension<Reporting>,
    headers: HeaderMap,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let mut page = Page::new(&lang);
    page.detail = true;
    page.csrf = session.csrf_token().await.unwrap_or_default();
    let actor = session.account_id().await;
    match runtime.cards(&lang, actor, Some(id), false, None).await {
        Ok((cards, next)) => {
            if let Some(actor) = actor
                && cards.first().is_some_and(|card| !card.owner)
            {
                page.can_report = reporting
                    .allows_link(runtime.pool.clone(), &runtime, actor, id)
                    .await;
            }
            if let Some(card) = cards.first() {
                page.featured = reporting.featured(&runtime, id).await;
                if let Some(actor) = actor
                    && card.owner
                    && card.state == "active"
                    && reporting.offers_featuring(page.featured)
                {
                    page.feature_link = Some(
                        reporting
                            .feature_link(&runtime.pool, &headers, actor, &lang, id)
                            .await,
                    );
                }
                page.seller = reporting.seller_link(&runtime, id).await;
            }
            page.cards = cards;
            page.next = next;
        }
        Err(e) => return failure(&lang, e),
    };
    answer(page, StatusCode::OK)
}
async fn payout_script(Path(lang): Path<String>) -> Response {
    if locale(&lang).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("payout.js"),
    )
        .into_response()
}

async fn new(
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    Extension(session): Extension<BrowserSession>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    sell_form(&runtime, &session, &lang, actor, StatusCode::OK).await
}

async fn sell_form(
    runtime: &Runtime,
    session: &BrowserSession,
    lang: &str,
    actor: Uuid,
    status: StatusCode,
) -> Response {
    let mut page = Page::new(lang);
    let quote = async {
        runtime.config.current()?;
        let hash = session.identity_hash().await.ok_or(Error::Denied)?;
        let hash = <[u8; 32]>::try_from(hash.as_slice()).map_err(|_| Error::Denied)?;
        let mut db = runtime.pool.acquire().await?;
        if !runtime.character_listings_available(&mut db).await? {
            return Ok(None);
        }
        let amount = runtime.character_deposit_quote(&mut db, actor).await?;
        if !super::super::listing_deposit::issue_browser_quote(
            &mut db,
            actor,
            &hash,
            page.request,
            amount,
        )
        .await?
        {
            return Err(Error::Denied);
        }
        Ok(Some(amount))
    }
    .await;
    match quote {
        Ok(Some(amount)) => {
            page.character_listings = true;
            page.deposit_amount = amount;
        }
        Ok(None) => {}
        Err(error) => return failure(lang, error),
    }
    page.create = true;
    page.restricted_currency_pairs = runtime.config.coin_maturity;
    page.csrf = session.csrf_token().await.unwrap_or_default();
    if status == StatusCode::CONFLICT {
        page.message = translated(lang, "deposit-quote-changed");
    }
    answer(page, status)
}

async fn create(
    HttpState(runtime): HttpState<Runtime>,
    Path(lang): Path<String>,
    headers: HeaderMap,
    Extension(session): Extension<BrowserSession>,
    input: Result<BrowserForm<NewAuction>, axum::extract::rejection::FormRejection>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let BrowserForm(mut input) = match input {
        Ok(form) => form,
        Err(rejection) => return form_failure(&lang, rejection),
    };
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    let hash = match session_hash(&headers) {
        Ok(hash) => hash,
        Err(e) => return failure(&lang, e),
    };
    if runtime.config.coin_maturity && input.currency == "PAIR" {
        let (kind, currency) = match input.kind.as_str() {
            "character-gold" => ("character", "GOLD"),
            "item-coins" => ("item", "COINS"),
            "item-gold" => ("item", "GOLD"),
            _ => return guided_failure(&lang, Error::Invalid, "check-listing"),
        };
        input.kind = kind.into();
        input.currency = currency.into();
    }
    if !(1..=14).contains(&input.duration_days) {
        return guided_failure(&lang, Error::Invalid, "check-days");
    }
    if input.quantity == 0 || input.starting_bid <= 0 {
        return guided_failure(&lang, Error::Invalid, "check-price");
    }
    if input.kind == "character"
        && (input.asset_id != input.seller_character_id || input.quantity != 1)
    {
        return guided_failure(&lang, Error::Invalid, "check-character");
    }
    match runtime
        .create_auction(actor, hash, input, Some(&session))
        .await
    {
        Ok(id) => Redirect::to(&format!("/{lang}/bazaar/{id}")).into_response(),
        Err(Error::DepositQuoteChanged) => {
            sell_form(&runtime, &session, &lang, actor, StatusCode::CONFLICT).await
        }
        Err(e) => {
            runtime
                .funding_failure(
                    &lang,
                    e,
                    actor,
                    FundingRequest::Deposit(runtime.config.listing_deposit_tc),
                )
                .await
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bid {
    request_id: Uuid,
    maximum: i64,
    buyer_character_id: Uuid,
    #[serde(rename = "_csrf")]
    _csrf: Option<String>,
}
async fn bid(
    HttpState(runtime): HttpState<Runtime>,
    Path((lang, id)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    input: Result<BrowserForm<Bid>, axum::extract::rejection::FormRejection>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let BrowserForm(input) = match input {
        Ok(form) => form,
        Err(rejection) => return form_failure(&lang, rejection),
    };
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    let Some(session_hash) = session.identity_hash().await else {
        return failure(&lang, Error::Denied);
    };
    if input.maximum <= 0 {
        return guided_failure(&lang, Error::Invalid, "check-maximum");
    }
    match runtime
        .bid_with_session(
            actor,
            id,
            input.maximum,
            input.buyer_character_id,
            input.request_id,
            Some(&session_hash),
        )
        .await
    {
        Ok(()) => Redirect::to(&format!("/{lang}/bazaar/{id}")).into_response(),
        Err(e) => {
            runtime
                .funding_failure(
                    &lang,
                    e,
                    actor,
                    FundingRequest::Bid {
                        listing: id,
                        maximum: input.maximum,
                    },
                )
                .await
        }
    }
}
pub(crate) fn session_hash(headers: &HeaderMap) -> Result<[u8; 32], Error> {
    let mut value = None;
    for header in headers.get_all(header::COOKIE) {
        for cookie in header.to_str().map_err(|_| Error::Denied)?.split(';') {
            if let Some((name, token)) = cookie.trim().split_once('=')
                && name == oteryn_web::session::COOKIE_NAME
            {
                if value.is_some()
                    || token.len() != 64
                    || !token.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(Error::Denied);
                }
                value = Some(Sha256::digest(token.as_bytes()).into());
            }
        }
    }
    value.ok_or(Error::Denied)
}
async fn rate(
    HttpState(limiter): HttpState<oteryn_web::ratelimit::RateLimiter>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let Some(session) = request.extensions().get::<BrowserSession>() else {
        return failure("en", Error::Denied);
    };
    let Some(actor) = session.account_id().await else {
        return failure("en", Error::Denied);
    };
    let Some(peer) = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    else {
        return failure("en", Error::Denied);
    };
    let source = match oteryn_web::ratelimit::client_source(peer.0, request.headers()) {
        Ok(source) => source,
        Err(_) => return failure("en", Error::Denied),
    };
    let mut keys = oteryn_web::ratelimit::Keys::source(source);
    keys.account = Some(actor.to_string());
    let policy = if request.uri().path().ends_with("/sell") {
        oteryn_web::ratelimit::NamedPolicy::MarketplaceListing
    } else if request.uri().path().ends_with("/discovery") {
        oteryn_web::ratelimit::NamedPolicy::MarketplaceWatch
    } else {
        oteryn_web::ratelimit::NamedPolicy::MarketplaceBid
    };
    let lang = if request.uri().path().starts_with("/pl/") {
        oteryn_web::Language::Pl
    } else {
        oteryn_web::Language::En
    };
    match limiter.check(policy, &[keys]).await {
        Ok(()) => next.run(request).await,
        Err(denial) => denial.response(lang, false),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Control {
    request_id: Uuid,
    action: String,
    #[serde(rename = "_csrf")]
    _csrf: Option<String>,
}
async fn control(
    HttpState(runtime): HttpState<Runtime>,
    Path((lang, id)): Path<(String, Uuid)>,
    Extension(session): Extension<BrowserSession>,
    headers: HeaderMap,
    input: Result<BrowserForm<Control>, axum::extract::rejection::FormRejection>,
) -> Response {
    if let Err(e) = locale(&lang) {
        return failure("en", e);
    }
    let BrowserForm(input) = match input {
        Ok(form) => form,
        Err(rejection) => return form_failure(&lang, rejection),
    };
    let Some(actor) = session.account_id().await else {
        return failure(&lang, Error::Denied);
    };
    let hash = match session_hash(&headers) {
        Ok(h) => h,
        Err(e) => return failure(&lang, e),
    };
    match runtime
        .control_with_session(
            actor,
            hash,
            id,
            input.request_id,
            &input.action,
            Some(&session),
        )
        .await
    {
        Ok(()) => Redirect::to(&format!("/{lang}/bazaar/{id}")).into_response(),
        Err(e) if input.action == "pay" => {
            runtime
                .funding_failure(&lang, e, actor, FundingRequest::Pay { listing: id })
                .await
        }
        Err(e) => guided_failure(
            &lang,
            e,
            match input.action.as_str() {
                "cancel" => "check-cancel",
                "resume" => "verify-resume",
                _ => "reload",
            },
        ),
    }
}

#[derive(sqlx::FromRow)]
struct Candidate {
    #[sqlx(flatten)]
    row: Listing,
    created_at: OffsetDateTime,
    #[sqlx(default)]
    publication_consent: Option<bool>,
    #[sqlx(default)]
    refusal_code: Option<String>,
    #[sqlx(default)]
    close_reason: Option<String>,
    #[sqlx(default)]
    failure_buyer: Option<Uuid>,
    #[sqlx(default)]
    reversal_buyer: Option<Uuid>,
    #[sqlx(default)]
    gold_pending: bool,
    #[sqlx(default)]
    failure_reason: Option<String>,
    #[sqlx(default)]
    failed_deadline: Option<OffsetDateTime>,
    #[sqlx(default)]
    released_amount: Option<i64>,
    #[sqlx(default)]
    forfeited: Option<i64>,
    #[sqlx(default)]
    outcome_at: Option<OffsetDateTime>,
    #[sqlx(default)]
    cancelling: bool,
    #[sqlx(default)]
    payment_buyer: Option<Uuid>,
    #[sqlx(default)]
    payment_deadline: Option<OffsetDateTime>,
    #[sqlx(default)]
    payment_due: Option<i64>,
    #[sqlx(default)]
    payment_applied: Option<i64>,
    #[sqlx(default)]
    payment_released: Option<i64>,
    #[sqlx(default)]
    payment_failed: bool,
    #[sqlx(default)]
    annulled: bool,
    #[sqlx(default)]
    deposit_amount: i64,
    #[sqlx(default)]
    deposit_waived: bool,
    #[sqlx(default)]
    deposit_refunded: bool,
}
impl std::ops::Deref for Candidate {
    type Target = Listing;
    fn deref(&self) -> &Listing {
        &self.row
    }
}
async fn candidate_page(
    db: &mut PgConnection,
    actor: Option<Uuid>,
    listing: Option<Uuid>,
    only_own: bool,
    cursor: Option<(OffsetDateTime, Uuid)>,
) -> Result<(Vec<Candidate>, String), Error> {
    const CANDIDATES: usize = 50;
    let mut rows: Vec<Candidate> = sqlx::query_as(
        "SELECT l.*,a.publication_consent,a.refusal_code,a.close_reason,
                f.buyer AS failure_buyer,f.reason AS failure_reason,f.deadline AS failed_deadline,
                purchase.payer_account_id AS reversal_buyer,
                EXISTS(SELECT FROM bazaar_authority_gold_bids g WHERE g.listing_id=l.id
                    AND g.phase IN ('pending','releasing')) AS gold_pending,
                n.forfeited,COALESCE(n.created_at,f.created_at,reversal.created_at) AS outcome_at,
                CASE WHEN f.buyer=$3 THEN COALESCE(p.original_reserve, (SELECT w.amount FROM wallet_operations w
                    WHERE w.reference_id=f.reservation AND w.account_id=f.buyer
                      AND w.kind='release' AND w.reason='Bazaar authority v1'
                    ORDER BY w.created_at DESC,w.id DESC LIMIT 1)) END AS released_amount,
                COALESCE(a.cancel_requested,false) AS cancelling,p.buyer AS payment_buyer,p.deadline AS payment_deadline,
                CASE WHEN p.listing_id IS NOT NULL THEN GREATEST(p.price-p.original_reserve,0) END AS payment_due,
                CASE WHEN p.listing_id IS NOT NULL THEN LEAST(p.price,p.original_reserve) END AS payment_applied,
                CASE WHEN p.listing_id IS NOT NULL THEN GREATEST(p.original_reserve-p.price,0) END AS payment_released,
                (f.listing_id IS NOT NULL OR v.listing_id IS NOT NULL) AS payment_failed,
                n.listing_id IS NOT NULL AS annulled,l.listing_deposit_tc AS deposit_amount,
                l.listing_deposit_waived AS deposit_waived,
                EXISTS(SELECT 1 FROM wallet_operations w
                       WHERE w.reference_id=l.id AND w.reason='bazaar-listing-deposit-refund') AS deposit_refunded
         FROM bazaar_listings l LEFT JOIN bazaar_authority_assets a ON a.listing_id=l.id
         LEFT JOIN bazaar_auction_payment_windows p ON p.listing_id=l.id
         LEFT JOIN bazaar_auction_annulments n ON n.listing_id=l.id
         LEFT JOIN bazaar_auction_funding_failures f ON f.listing_id=l.id
         LEFT JOIN bazaar_funding_reversals v ON v.listing_id=l.id
         LEFT JOIN coin_purchase_orders purchase ON purchase.id=v.order_id
         LEFT JOIN coin_purchase_reversals reversal ON reversal.order_id=v.order_id
         WHERE ($1::uuid IS NULL OR l.id=$1)
           AND (a.listing_id IS NOT NULL OR (l.kind='item' AND l.owner=$3 AND ($2 OR $1 IS NOT NULL)))
           AND (NOT $2 OR l.owner=$3 OR p.buyer=$3 OR f.buyer=$3 OR purchase.payer_account_id=$3
                OR EXISTS(SELECT FROM bazaar_settlements s WHERE s.listing_id=l.id AND s.buyer=$3)
                OR EXISTS(SELECT FROM bazaar_authority_gold_sales s WHERE s.listing_id=l.id AND s.buyer=$3))
           AND ((l.state='active' AND p.listing_id IS NULL AND (l.ends_at>clock_timestamp() OR l.leader=$3)) OR l.owner=$3 OR p.buyer=$3 OR f.buyer=$3 OR purchase.payer_account_id=$3
                OR EXISTS(SELECT 1 FROM bazaar_settlements s WHERE s.listing_id=l.id AND s.buyer=$3)
                OR EXISTS(SELECT 1 FROM bazaar_authority_gold_sales s WHERE s.listing_id=l.id AND s.buyer=$3))
           AND ($4::timestamptz IS NULL OR (l.created_at,l.id)<($4,$5))
         ORDER BY l.created_at DESC,l.id DESC LIMIT $6",
    )
    .bind(listing)
    .bind(only_own)
    .bind(actor)
    .bind(cursor.map(|c| c.0))
    .bind(cursor.map(|c| c.1))
    .bind((CANDIDATES + 1) as i64)
    .fetch_all(db)
    .await?;
    let next = if rows.len() > CANDIDATES {
        rows.truncate(CANDIDATES);
        let last = &rows[CANDIDATES - 1];
        format!("{}:{}", last.created_at.unix_timestamp_nanos(), last.id)
    } else {
        String::new()
    };
    Ok((rows, next))
}
#[cfg(test)]
mod catalogue_tests {
    use super::*;
    use crate::game::authority_tests::{BrowserFixture, uid};
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use tower::ServiceExt;

    #[test]
    fn auction_close_labels_follow_the_recorded_reason() {
        assert_eq!(auction_status("cancelled", None, None, false), "closed");
        assert_eq!(
            auction_status("cancelled", Some("unsold"), None, false),
            "unsold"
        );
        assert_eq!(
            auction_status("cancelled", Some("owner_cancel"), None, false),
            "cancelled"
        );
        assert_eq!(auction_status("cancelled", None, None, true), "sale-failed");
        assert_eq!(
            auction_status("closing", Some("unsold"), None, false),
            "auction-closing"
        );
        assert_eq!(
            auction_status(
                "cancelled",
                None,
                Some("CHAR_CMD_CHARACTER_IN_SESSION"),
                false
            ),
            "leave-game"
        );
    }

    #[test]
    fn auction_outcomes_and_refusals_are_localized() {
        assert_eq!(refusal_hint("unknown"), "refused");
        assert_eq!(
            refusal_hint("CHAR_CMD_BAZAAR_STALE_REVISION"),
            "refresh-asset"
        );
        assert_eq!(funding_reason("seller_capacity"), "seller-unavailable");
        assert_eq!(funding_reason("escrow_unavailable"), "return-unconfirmed");
        for key in [
            "draft",
            "checking",
            "closed",
            "cancelled",
            "unsold",
            "reserve-lost",
            "reserve-returned",
            "reserve-forfeited",
            "seller-unavailable",
            "payment-reversed",
            "window-unavailable",
            "return-unconfirmed",
            "character-returned",
            "unlock-pending",
            "verify-resume",
            "check-payment",
            "check-bid",
            "check-cancel",
            "check-form",
            "check-days",
            "check-character",
            "check-price",
            "check-maximum",
            "raise-bid",
            "top-up",
            "top-up-return",
            "shop-off",
            "login-bid",
            "refresh-asset",
            "refused",
        ] {
            let en = translated("en", key);
            let pl = translated("pl", key);
            assert!(!en.is_empty() && !pl.is_empty(), "{key}");
            assert_ne!(en, pl, "{key}");
        }
    }

    #[test]
    fn payout_preview_is_localized_before_submission() -> Result<(), askama::Error> {
        for (lang, rate, label) in [
            ("en", "2.5%", "You receive at the starting price"),
            (
                "pl",
                "2,5%",
                "Otrzymasz przy sprzedaży po cenie wywoławczej",
            ),
        ] {
            let mut page = Page::new(lang);
            assert!(!page.render()?.contains("payout.js"));
            page.create = true;
            page.character_listings = true;
            page.deposit_amount = 50;
            for paired in [true, false] {
                page.restricted_currency_pairs = paired;
                let html = page.render()?;
                assert!(html.contains(rate) && html.contains(label));
                assert!(html.contains(&format!("/{lang}/account/bazaar/payout.js")));
                assert!(html.contains(&format!("50 {}", translated(lang, "deposit-coins"))));
            }
        }
        Ok(())
    }

    #[test]
    fn sale_commission_rate_is_localized() -> Result<(), Box<dyn std::error::Error>> {
        for (lang, currency, expected) in [
            ("en", Currency::Coins, "(rate 10%)"),
            ("pl", Currency::Coins, "(stawka 10%)"),
            ("en", Currency::Gold, "(rate 2.5%)"),
            ("pl", Currency::Gold, "(stawka 2,5%)"),
        ] {
            let label = Page::new(lang).sale_commission_rate(&currency.commission(10_000)?);
            assert_eq!(label.replace(['\u{2068}', '\u{2069}'], ""), expected);
        }
        Ok(())
    }

    async fn discovery_request(
        db: &BrowserFixture,
        query: &str,
        cookie: Option<&str>,
        form: Option<&str>,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let mut request = Request::builder().uri(format!("/en/bazaar/discovery{query}"));
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if form.is_some() {
            request = request
                .method("POST")
                .header(header::ORIGIN, "https://portal.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let mut request = request.body(Body::from(form.unwrap_or_default().to_owned()))?;
        request
            .extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                12345,
            ))));
        let response = db.runtime.browser_router().oneshot(request).await?;
        let status = response.status();
        if status == StatusCode::OK {
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-store, private"
            );
        }
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        Ok((status, String::from_utf8(body.to_vec())?))
    }

    async fn discovery_cookie(
        db: &BrowserFixture,
        actor: Uuid,
        token: &str,
        csrf: &str,
    ) -> Result<String, sqlx::Error> {
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,'test',now()+interval '1 hour',now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(actor).bind(csrf).execute(&db.pool).await?;
        Ok(format!("{}={token}", oteryn_web::session::COOKIE_NAME))
    }

    #[tokio::test]
    async fn postgres_auction_maturity_displays_private_reserve_and_proceeds()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let mut db = BrowserFixture::new().await;
        let listing = uid("20");
        let seller = uid("11");
        let buyer = uid("13");
        let mut tx = db.pool.begin().await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1),($2)")
            .bind(seller)
            .bind(buyer)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE bazaar_listings SET leader=$2,leader_max=15000,reservation=id WHERE id=$1",
        )
        .bind(listing)
        .bind(buyer)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO bazaar_coin_holds(id,account_id,amount) VALUES($1,$2,1500)")
            .bind(listing)
            .bind(buyer)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        let render = async |db: &BrowserFixture, actor, lang| {
            let mut page = Page::new(lang);
            page.detail = true;
            page.request = uid("50");
            page.cards = db
                .runtime
                .cards(lang, actor, Some(listing), false, None)
                .await?
                .0;
            Ok::<_, Box<dyn std::error::Error>>(page.render()?)
        };
        let (off_en, off_pl) = (
            render(&db, Some(buyer), "en").await?,
            render(&db, Some(buyer), "pl").await?,
        );
        Arc::make_mut(&mut db.runtime.config).coin_maturity = true;
        for (lang, currency, label, off) in [
            ("en", "Coins", "Bid reserve", off_en),
            ("pl", "Coiny", "Rezerwacja oferty", off_pl),
        ] {
            let html = render(&db, Some(buyer), lang).await?;
            assert!(html.contains(&format!("<dt>{label}</dt><dd>1500 {currency}</dd>")));
            assert!(!off.contains(label));
            assert!(!render(&db, Some(seller), lang).await?.contains(label));
            assert!(!render(&db, None, lang).await?.contains(label));
        }

        // Existing payment-window fields render for the winner in both locales.
        sqlx::query(
            "INSERT INTO bazaar_auction_payment_windows
             (listing_id,buyer,reservation,price,original_reserve,deadline,forfeit_key)
             VALUES($1,$2,$1,10000,1500,'2090-01-03 12:30 UTC',$3)",
        )
        .bind(listing)
        .bind(buyer)
        .bind(uid("55"))
        .execute(&db.pool)
        .await?;
        for (lang, currency, applied, due, deadline) in [
            (
                "en",
                "Coins",
                "Bid reserve applied",
                "Amount due",
                "Payment deadline (UTC)",
            ),
            (
                "pl",
                "Coiny",
                "Wykorzystana rezerwa licytacji",
                "Kwota do zapłaty",
                "Termin płatności (UTC)",
            ),
        ] {
            let html = render(&db, Some(buyer), lang).await?;
            assert!(html.contains(&format!("<dt>{applied}</dt>\n  <dd>1500 {currency}</dd>")));
            assert!(html.contains(&format!("<dt>{due}</dt>\n  <dd>8500 {currency}</dd>")));
            assert!(html.contains(deadline));
            assert!(html.contains(r#"datetime="2090-01-03T12:30:00Z""#));
            assert!(!render(&db, Some(seller), lang).await?.contains(deadline));
        }

        let mut tx = db.pool.begin().await?;
        let sale = uid("51");
        let capture = uid("52");
        let seller_lot = uid("53");
        crate::lifecycle::write_coin_sale(
            &mut tx,
            &crate::Settlement {
                id: sale,
                listing_id: listing,
                buyer,
                seller,
                currency: Currency::Coins,
                amount: 10000,
                commission: 1000,
                seller_net: 9000,
                reservation: listing,
            },
            "maturity-ui",
        )
        .await?;
        crate::lifecycle::write_listing(
            &mut tx,
            listing,
            crate::lifecycle::Event::Listing(State::AwaitingDelivery),
        )
        .await?;
        sqlx::query(
            "INSERT INTO wallet_operations(id,kind,account_id,amount)
                    VALUES($1,'settlement',$3,10000),($2,'settlement',$3,3600)",
        )
        .bind(capture)
        .bind(seller_lot)
        .bind(seller)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
             VALUES($1,$2,$3,9000,0)",
        )
        .bind(uid("56"))
        .bind(capture)
        .bind(seller)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO wallet_purchase_lots
            (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
             sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
             VALUES($1,$2,$1,'fixture',$1::uuid::text,'test:sandbox',true,
                    '2090-01-01 10:15 UTC'::timestamptz-interval '30 days',
                    '2090-01-01 10:15 UTC',30,'test',3600,3600)",
        )
        .bind(seller_lot)
        .bind(seller)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO wallet_lot_allocations(operation_id,position,purchase_id,coins,was_pending)
                     VALUES($1,1,$2,4000,true)")
            .bind(capture).bind(seller_lot).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO wallet_bazaar_sale_allocations
                     (id,sale_id,capture_operation_id,position,purchase_id,seller_lot_id,gross_before,gross,net)
                     VALUES($1,$2,$3,1,$4,$4,0,4000,3600)")
            .bind(uid("54")).bind(sale).bind(capture).bind(seller_lot).execute(&mut *tx).await?;
        crate::lifecycle::complete_coin_sale(&mut tx, listing).await?;
        crate::lifecycle::write_listing(
            &mut tx,
            listing,
            crate::lifecycle::Event::Listing(State::Completed),
        )
        .await?;
        tx.commit().await?;

        for (lang, currency, commission, rate, transferable, pending, date) in [
            (
                "en",
                "Coins",
                "Commission",
                "rate",
                "Transferable proceeds",
                "Pending proceeds",
                "Jan 1, 2090, 10:15:00 UTC",
            ),
            (
                "pl",
                "Coiny",
                "Prowizja",
                "stawka",
                "Wpływy do przekazania",
                "Oczekujące wpływy",
                "01.01.2090, 10:15:00 UTC",
            ),
        ] {
            let html = render(&db, Some(seller), lang).await?;
            let commission_row =
                format!("<p><span>{commission}: 1000 {currency}</span> ({rate} 10%)</p>");
            assert!(
                html.replace(['\u{2068}', '\u{2069}'], "")
                    .contains(&commission_row)
            );
            assert!(html.contains(&format!("<dt>{transferable}</dt><dd>5400 {currency}</dd>")));
            assert!(html.contains(&format!("<dt>{pending}</dt><dd>3600 {currency}</dd>")));
            assert!(html.contains(&format!("<dt>{date}</dt><dd>3600 {currency}</dd>")));
            let buyer_html = render(&db, Some(buyer), lang).await?;
            assert!(!buyer_html.contains(pending));
            assert!(!buyer_html.contains(date));
            for receipt in [&html, &buyer_html] {
                assert!(receipt.contains(&sale.to_string()));
                for (label, amount) in [
                    ("sale-gross", 10000),
                    ("sale-commission", 1000),
                    ("sale-held", 3600),
                ] {
                    assert!(
                        receipt
                            .contains(&format!("{}: {amount} {currency}", translated(lang, label)))
                    );
                }
            }
            assert!(buyer_html.contains(&format!(
                "{}: 9000 {currency}",
                translated(lang, "seller-receives")
            )));
            assert!(matches!(
                render(&db, None, lang).await,
                Err(error) if matches!(error.downcast_ref::<Error>(), Some(Error::NotFound))
            ));
        }
        for (lang, maturity, recovery, insufficient, lot_date, recovery_date) in [
            (
                "en",
                "5400 transferable",
                "Outgoing coins are on hold until",
                "Insufficient funds.",
                "Jan 1, 2090, 10:15:00 UTC",
                "Jan 2, 2090, 12:30:00 UTC",
            ),
            (
                "pl",
                "Obecnie możesz przekazać 5400",
                "Wysyłanie monet jest wstrzymane do",
                "Niewystarczające środki.",
                "01.01.2090, 10:15:00 UTC",
                "02.01.2090, 12:30:00 UTC",
            ),
        ] {
            let until = time::macros::datetime!(2090-01-02 12:30 UTC);
            let hold = || Error::OutgoingGuard(oteryn_wallet::Refusal::SensitiveHold { until });
            for (amount, error, message, date) in [
                (5401, Error::CoinsPendingMaturity, maturity, Some(lot_date)),
                (5400, hold(), recovery, Some(recovery_date)),
                (5401, hold(), maturity, Some(recovery_date)),
                (9001, hold(), insufficient, None),
            ] {
                let response = db
                    .runtime
                    .funding_failure(lang, error, seller, FundingRequest::Deposit(amount))
                    .await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024).await?;
                let html = std::str::from_utf8(&bytes)?.replace(['\u{2068}', '\u{2069}'], "");
                assert!(html.contains(message), "{html}");
                match date {
                    Some(date) => assert!(html.contains(date), "{html}"),
                    None => assert!(!html.contains("2090"), "{html}"),
                }
            }
        }
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn r2_detail_offers_only_available_owner_controls()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::deposited_item(false).await;
        let listing = uid("20");
        let seller = uid("11");
        let buyer = uid("13");
        let csrf = "b".repeat(64);
        let token = "a".repeat(64);
        sqlx::query(
            "INSERT INTO account_mfa_totp(account_id,secret,confirmed)
                     VALUES($1,$2,true) ON CONFLICT(account_id) DO NOTHING",
        )
        .bind(seller)
        .bind([0_u8; 32].as_slice())
        .execute(&db.pool)
        .await?;
        let owner = discovery_cookie(&db, seller, &token, &csrf).await?;
        let other = discovery_cookie(&db, buyer, &"c".repeat(64), &csrf).await?;
        sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '10 minutes'")
            .execute(&db.pool)
            .await?;
        let path = format!("/en/bazaar/{listing}");
        let app = db.runtime.browser_router();
        let get = || async {
            let response = app
                .clone()
                .oneshot(
                    Request::get(&path)
                        .header(header::COOKIE, &owner)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024).await?;
            Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(bytes.to_vec())?)
        };
        let post = |cookie: &str, action: &str, csrf: &str| {
            let mut request = Request::post(format!("/en/account/bazaar/{listing}/control"))
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, "https://portal.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={csrf}&request_id={}&action={action}",
                    Uuid::now_v7()
                )))?;
            request
                .extensions_mut()
                .insert(ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    12345,
                ))));
            Ok::<_, axum::http::Error>(request)
        };
        let resume = r#"name="action" value="resume""#;
        let cancel = r#"name="action" value="cancel""#;
        let draft = get().await?;
        assert!(draft.contains(resume));
        assert!(draft.contains(cancel));
        for (cookie, token, expected) in [
            (owner.as_str(), "invalid", StatusCode::FORBIDDEN),
            (other.as_str(), csrf.as_str(), StatusCode::FORBIDDEN),
            (owner.as_str(), csrf.as_str(), StatusCode::SEE_OTHER),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post(cookie, "resume", token)?)
                    .await?
                    .status(),
                expected
            );
        }
        let set_state = |state| {
            oteryn_db::transaction::run_transaction(&db.pool, async move |tx| {
                crate::lifecycle::write_listing(
                    tx.connection().await?,
                    listing,
                    crate::lifecycle::Event::Listing(state),
                )
                .await
            })
        };
        set_state(State::Active).await?;
        let open = get().await?;
        let (status, visitor) = status_and_body(&app, &path, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(visitor.contains("/en/login"));
        assert!(!visitor.contains(r#"name="maximum""#));
        assert!(!open.contains(resume));
        assert!(open.contains(cancel));
        sqlx::query(
            "UPDATE bazaar_listings SET leader=$2,leader_max=price,reservation=id WHERE id=$1",
        )
        .bind(listing)
        .bind(buyer)
        .execute(&db.pool)
        .await?;
        for awaiting_delivery in [false, true] {
            if awaiting_delivery {
                set_state(State::AwaitingDelivery).await?;
            }
            let html = get().await?;
            assert!(!html.contains(resume));
            assert!(!html.contains(cancel));
            for action in ["resume", "cancel"] {
                assert_eq!(
                    app.clone()
                        .oneshot(post(&owner, action, &csrf)?)
                        .await?
                        .status(),
                    StatusCode::FORBIDDEN
                );
            }
        }
        let requests: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM bazaar_authority_browser_requests WHERE listing_id=$1",
        )
        .bind(listing)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(requests, 1);
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn r2_detail_links_reporting_for_eligible_foreign_listing()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let seller = uid("11");
        let reporter = uid("13");
        let csrf = "b".repeat(64);
        let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
        let visitor = discovery_cookie(&db, reporter, &"a".repeat(64), &csrf).await?;
        let enabled = |key: &str| (key == "OTERYN_BAZAAR_MODERATION").then(|| "true".to_owned());
        let app = db
            .runtime
            .browser_router_from(&enabled)
            .merge(crate::moderation::web::configured_router_from(
                db.pool.clone(),
                Some(db.runtime.clone()),
                &enabled,
            ))
            .layer(Extension(oteryn_web::csrf::CsrfConfig {
                trusted_origins: vec!["https://portal.test".into()],
                ..Default::default()
            }));
        let disabled = db.runtime.browser_router_from(&|_| None);
        let get = |path: &str, cookie: &str| {
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
        };
        for (lang, label) in [("en", "Report listing"), ("pl", "Zgłoś ofertę")] {
            let detail = format!("/{lang}/bazaar/{listing}");
            let report = format!("/{lang}/account/bazaar/{listing}/report");
            for (router, cookie, linked) in [
                (&app, visitor.as_str(), true),
                (&app, owner.as_str(), false),
                (&app, "", false),
                (&disabled, visitor.as_str(), false),
            ] {
                let response = router.clone().oneshot(get(&detail, cookie)?).await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html = String::from_utf8(
                    axum::body::to_bytes(response.into_body(), 128 * 1024)
                        .await?
                        .to_vec(),
                )?;
                assert_eq!(
                    html.contains(&format!(r#"href="{report}">{label}</a>"#)),
                    linked
                );
                assert_eq!(html.contains(&report), linked);
            }
            assert_eq!(
                app.clone().oneshot(get(&report, &visitor)?).await?.status(),
                StatusCode::OK
            );
        }
        let submitted = app
            .clone()
            .oneshot(
                Request::post(format!("/en/account/bazaar/{listing}/report"))
                    .header(header::COOKIE, &visitor)
                    .header(header::HOST, "portal.test")
                    .header(header::ORIGIN, "https://portal.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&id={}&category=fraud&detail=Evidence+for+moderation",
                        Uuid::now_v7()
                    )))?,
            )
            .await?;
        assert_eq!(submitted.status(), StatusCode::SEE_OTHER);
        let location = submitted.headers()[header::LOCATION].to_str()?;
        assert_eq!(location, format!("/en/bazaar/{listing}"));
        for (lang, detail) in [
            ("en", location.to_owned()),
            ("pl", format!("/pl/bazaar/{listing}")),
        ] {
            let report = format!("/{lang}/account/bazaar/{listing}/report");
            let response = app.clone().oneshot(get(&detail, &visitor)?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = axum::body::to_bytes(response.into_body(), 128 * 1024).await?;
            assert!(!std::str::from_utf8(&html)?.contains(&report));
            assert_eq!(
                app.clone().oneshot(get(&report, &visitor)?).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
        sqlx::query(
            "UPDATE bazaar_reports SET state='dismissed',reviewed_by=$2 WHERE listing_id=$1",
        )
        .bind(listing)
        .bind(seller)
        .execute(&db.pool)
        .await?;
        let report = format!("/en/account/bazaar/{listing}/report");
        assert_eq!(
            app.clone().oneshot(get(&report, &visitor)?).await?.status(),
            StatusCode::OK
        );
        sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
            .bind(reporter)
            .execute(&db.pool)
            .await?;
        let detail = app
            .clone()
            .oneshot(get(&format!("/en/bazaar/{listing}"), &visitor)?)
            .await?;
        assert_eq!(detail.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(detail.into_body(), 128 * 1024)
                .await?
                .to_vec(),
        )?;
        assert!(!html.contains(&format!("/en/account/bazaar/{listing}/report")));
        db.end().await;
        Ok(())
    }

    async fn status_and_body(
        app: &Router,
        path: &str,
        cookie: &str,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, cookie)
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        4000,
                    ))))
                    .body(Body::empty())?,
            )
            .await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 262_144).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    #[tokio::test]
    async fn postgres_seller_profile_requires_consent_and_current_facts()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let seller = uid("11");
        let listing = uid("20");
        sqlx::query("INSERT INTO character_profiles(account_id,character_id,is_main_character,hidden,show_account) VALUES($1,$2,true,false,true)")
            .bind(seller).bind(uid("21")).execute(&db.pool).await?;
        sqlx::query("UPDATE accounts SET public_account_association=true WHERE id=$1")
            .bind(seller)
            .execute(&db.pool)
            .await?;
        let characters = CharacterAuthority {
            service: oteryn_characters::profile::Service::new(
                db.pool.clone(),
                oteryn_characters::lcfa::Settings {
                    enabled: true,
                    environment: oteryn_core::Environment::Testing,
                    source_authority: db.runtime.config.authority.config.receipt_authority.clone(),
                    ..Default::default()
                },
                true,
            ),
        };
        let lookup = |key: &str| {
            matches!(key, "OTERYN_BAZAAR_MODERATION" | "OTERYN_BAZAAR_PROFILES")
                .then(|| "true".to_owned())
        };
        let build = |lookup: &dyn Fn(&str) -> Option<String>| {
            let reporting =
                Reporting::from_lookup(&db.pool, lookup).with_characters(characters.clone());
            db.runtime.browser_router_with(reporting.clone()).merge(
                crate::moderation::web::configured_router_with(
                    db.pool.clone(),
                    &db.runtime,
                    reporting,
                ),
            )
        };
        let app = build(&lookup);
        let public = uid("21");
        let profile = format!("/en/bazaar/sellers/{public}");
        let detail = format!("/en/bazaar/{listing}");
        let link = format!("href=\"{profile}\"");

        let (status, body) = status_and_body(&app, &profile, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Fixture</h2>"));
        assert!(body.contains(&format!("href=\"/en/bazaar/{listing}\"")));
        assert!(!body.contains("plat3-seller"));
        assert!(!body.contains(&seller.to_string()));
        let (_, page) = status_and_body(&app, &detail, "").await?;
        assert!(page.contains(&link));
        assert!(!page.contains(&seller.to_string()));

        // One connection serves both pages: none is held while another is taken.
        let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(&db.pool)
            .await?;
        let single = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .after_connect(move |connection, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(schema)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect_with((*db.pool.connect_options()).clone())
            .await?;
        let mut runtime = db.runtime.clone();
        runtime.pool = single.clone();
        let mut narrow_characters = characters.clone();
        narrow_characters.service = oteryn_characters::profile::Service::new(
            single.clone(),
            oteryn_characters::lcfa::Settings {
                enabled: true,
                environment: oteryn_core::Environment::Testing,
                source_authority: db.runtime.config.authority.config.receipt_authority.clone(),
                ..Default::default()
            },
            true,
        );
        let reporting = Reporting::from_lookup(&single, &lookup).with_characters(narrow_characters);
        let narrow = runtime.browser_router_with(reporting.clone()).merge(
            crate::moderation::web::configured_router_with(single.clone(), &runtime, reporting),
        );
        assert_eq!(
            status_and_body(&narrow, &profile, "").await?.0,
            StatusCode::OK
        );
        let (status, page) = status_and_body(&narrow, &detail, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(&link));
        single.close().await;

        let (status, body) =
            status_and_body(&app, &format!("/pl/bazaar/sellers/{public}"), "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Data dołączenia"));

        for bad in [
            // An account identifier is as unknown as any other.
            seller.to_string(),
            uid("13").to_string(),
            uid("14").to_string(),
            Uuid::now_v7().to_string(),
            Uuid::nil().to_string(),
            "not-an-id".to_owned(),
        ] {
            let path = format!("/en/bazaar/sellers/{bad}");
            assert_eq!(
                status_and_body(&app, &path, "").await?.0,
                StatusCode::NOT_FOUND,
                "{bad}"
            );
        }
        let off =
            build(&|key: &str| (key == "OTERYN_BAZAAR_MODERATION").then(|| "true".to_owned()));
        assert_eq!(
            status_and_body(&off, &profile, "").await?.0,
            StatusCode::NOT_FOUND
        );
        assert!(!status_and_body(&off, &detail, "").await?.1.contains(&link));

        for (hide, restore) in [
            (
                "UPDATE character_profiles SET hidden=true",
                "UPDATE character_profiles SET hidden=false",
            ),
            (
                "UPDATE character_profiles SET show_account=false",
                "UPDATE character_profiles SET show_account=true",
            ),
            (
                "UPDATE character_profiles SET is_main_character=false",
                "UPDATE character_profiles SET is_main_character=true",
            ),
            (
                "UPDATE accounts SET public_account_association=false",
                "UPDATE accounts SET public_account_association=true",
            ),
            (
                "UPDATE accounts SET character_profiles_hidden=true",
                "UPDATE accounts SET character_profiles_hidden=false",
            ),
            (
                "UPDATE accounts SET email_verified_at=NULL",
                "UPDATE accounts SET email_verified_at=now()",
            ),
            (
                "UPDATE account_character_snapshots SET invalid=true",
                "UPDATE account_character_snapshots SET invalid=false",
            ),
            (
                "UPDATE account_character_feed SET complete_through=complete_through-3600",
                "UPDATE account_character_feed SET complete_through=complete_through+3600",
            ),
        ] {
            sqlx::query(hide).execute(&db.pool).await?;
            assert_eq!(
                status_and_body(&app, &profile, "").await?.0,
                StatusCode::NOT_FOUND,
                "{hide}"
            );
            assert!(
                !status_and_body(&app, &detail, "").await?.1.contains(&link),
                "{hide}"
            );
            sqlx::query(restore).execute(&db.pool).await?;
            assert_eq!(
                status_and_body(&app, &profile, "").await?.0,
                StatusCode::OK,
                "{restore}"
            );
        }
        // The listed character needs its own consent, not only the main one.
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Second','AVAILABLE')")
            .bind(seller).bind(uid("23")).bind(uid("12")).execute(&db.pool).await?;
        sqlx::query("UPDATE character_profiles SET is_main_character=false")
            .execute(&db.pool)
            .await?;
        sqlx::query("INSERT INTO character_profiles(account_id,character_id,is_main_character,hidden,show_account) VALUES($1,$2,true,false,true)")
            .bind(seller).bind(uid("23")).execute(&db.pool).await?;
        let second = format!("/en/bazaar/sellers/{}", uid("23"));
        let second_link = format!("href=\"{second}\"");
        let listed = format!("href=\"/en/bazaar/{listing}\"");
        let (status, body) = status_and_body(&app, &second, "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&listed));
        assert!(
            status_and_body(&app, &detail, "")
                .await?
                .1
                .contains(&second_link)
        );
        for (hidden, show_account) in [(true, true), (false, false)] {
            sqlx::query(
                "UPDATE character_profiles SET hidden=$1,show_account=$2 WHERE character_id=$3",
            )
            .bind(hidden)
            .bind(show_account)
            .bind(uid("21"))
            .execute(&db.pool)
            .await?;
            let (status, body) = status_and_body(&app, &second, "").await?;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains(&listed));
            assert!(
                !status_and_body(&app, &detail, "")
                    .await?
                    .1
                    .contains("/bazaar/sellers/")
            );
        }

        // Earlier listings without discovery evidence do not fill the public page.
        sqlx::query(
            "UPDATE character_profiles SET hidden=false,show_account=true WHERE character_id=$1",
        )
        .bind(uid("21"))
        .execute(&db.pool)
        .await?;
        db.seed_unwatched_listings(listing, 50, 1).await?;
        assert!(
            status_and_body(&app, &second, "")
                .await?
                .1
                .contains(&listed)
        );
        assert!(
            status_and_body(&app, &detail, "")
                .await?
                .1
                .contains(&second_link)
        );

        // A newer recovery generation than the runtime's fence.
        sqlx::query("UPDATE bazaar_game_issuer SET recovery_generation=4")
            .execute(&db.pool)
            .await?;
        assert_eq!(
            status_and_body(&app, &second, "").await?.0,
            StatusCode::NOT_FOUND
        );
        db.end().await;
        Ok(())
    }

    async fn promotion_effects(db: &BrowserFixture) -> Result<(i64, i64, i64), sqlx::Error> {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM bazaar_promotions),
                    (SELECT count(*) FROM wallet_operations WHERE reason='bazaar-promotion'),
                    (SELECT COALESCE(sum(available_delta),0)::bigint FROM wallet_entries
                     WHERE account_id=$1)",
        )
        .bind(uid("11"))
        .fetch_one(&db.pool)
        .await
    }

    async fn fund_seller(
        db: &BrowserFixture,
        coins: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let operation = Uuid::now_v7();
        let mut tx = db.pool.begin().await?;
        sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(uid("11"))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,'adjustment',$2,$3)")
            .bind(operation).bind(uid("11")).bind(coins).execute(&mut *tx).await?;
        oteryn_wallet::credit_in(&mut tx, operation, uid("11"), coins).await?;
        tx.commit().await?;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_promotion_is_an_own_use_spend_with_its_own_refusals()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        // (mature coins, immature coins, immature coins left after paying 25)
        for (mature, immature, left) in [(0_i64, 25_i64, 0_i64), (100, 10, 0), (0, 40, 15)] {
            let db = BrowserFixture::new().await;
            let seller = uid("11");
            let listing = uid("20");
            let csrf = "b".repeat(64);
            sqlx::query(
                "INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)",
            )
            .bind(seller)
            .bind([0_u8; 32].as_slice())
            .execute(&db.pool)
            .await?;
            let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
            sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '10 minutes'")
                .execute(&db.pool)
                .await?;
            let fee = Uuid::now_v7();
            sqlx::query("INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason)
                         VALUES($1,$2,1000,250,0,25,'Qualified test fee')")
                .bind(fee).bind(seller).execute(&db.pool).await?;
            if mature > 0 {
                fund_seller(&db, mature).await?;
            }
            fund_seller(&db, immature).await?;
            let purchase = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO wallet_purchase_lots
                 (purchase_id,account_id,credit_operation_id,provider,capture_id,method_code,
                  sandbox,purchased_at,matures_at,hold_days,policy_revision,credited,remaining)
                 SELECT $1,$2,id,'fixture',$1::text,'fixture:card',false,
                        now(),now()+interval '720 hours',30,'fixture',$3,$3
                 FROM wallet_operations WHERE account_id=$2 ORDER BY id DESC LIMIT 1",
            )
            .bind(purchase)
            .bind(seller)
            .bind(immature)
            .execute(&db.pool)
            .await?;
            let lookup = |key: &str| {
                matches!(
                    key,
                    "OTERYN_BAZAAR_MODERATION"
                        | "OTERYN_BAZAAR_PROMOTIONS"
                        | "OTERYN_WALLET_ENABLED"
                )
                .then(|| "true".to_owned())
            };
            let reporting = Reporting::from_lookup(&db.pool, &lookup);
            let app = db
                .runtime
                .browser_router_with(reporting.clone())
                .merge(crate::moderation::web::configured_router_with(
                    db.pool.clone(),
                    &db.runtime,
                    reporting,
                ))
                .layer(Extension(oteryn_web::csrf::CsrfConfig {
                    trusted_origins: vec!["https://portal.test".into()],
                    ..Default::default()
                }));
            let id = Uuid::now_v7();
            let submit = || {
                let app = app.clone();
                let request = Request::post(format!("/en/account/bazaar/{listing}/promote"))
                    .header(header::COOKIE, &owner)
                    .header(header::HOST, "portal.test")
                    .header(header::ORIGIN, "https://portal.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        4000,
                    ))))
                    .body(Body::from(format!(
                        "_csrf={csrf}&id={id}&fee_revision={fee}&amount=25"
                    )));
                async move {
                    let response = app.oneshot(request?).await?;
                    let status = response.status();
                    let bytes = axum::body::to_bytes(response.into_body(), 262_144).await?;
                    Ok::<_, Box<dyn std::error::Error>>((
                        status,
                        String::from_utf8(bytes.to_vec())?,
                    ))
                }
            };

            // A staff freeze still refuses, with its own message.
            let staff = uid("13");
            let mut tx = db.pool.begin().await?;
            oteryn_wallet::freeze_outgoing_in(
                &mut tx,
                Uuid::now_v7(),
                seller,
                staff,
                "review",
                "Reviewed account change",
            )
            .await?;
            tx.commit().await?;
            let (status, body) = submit().await?;
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(body.contains("Outgoing coins are frozen on this account."));
            let mut tx = db.pool.begin().await?;
            oteryn_wallet::unfreeze_outgoing_in(
                &mut tx,
                Uuid::now_v7(),
                seller,
                staff,
                "Account review completed",
            )
            .await?;
            tx.commit().await?;
            assert_eq!(promotion_effects(&db).await?, (0, 0, mature + immature));

            assert_eq!(submit().await?.0, StatusCode::SEE_OTHER);
            assert_eq!(
                promotion_effects(&db).await?,
                (1, 1, mature + immature - 25)
            );
            let remaining: i64 = sqlx::query_scalar(
                "SELECT remaining FROM wallet_purchase_lots WHERE purchase_id=$1",
            )
            .bind(purchase)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(remaining, left);
            db.end().await;
        }

        // Coin debt has its own message and nothing is written.
        let db = BrowserFixture::new().await;
        let seller = uid("11");
        let csrf = "b".repeat(64);
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(seller)
            .bind([0_u8; 32].as_slice())
            .execute(&db.pool)
            .await?;
        let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
        sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '10 minutes'")
            .execute(&db.pool)
            .await?;
        let fee = Uuid::now_v7();
        sqlx::query("INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason)
                     VALUES($1,$2,1000,250,0,25,'Qualified test fee')")
            .bind(fee).bind(seller).execute(&db.pool).await?;
        fund_seller(&db, 100).await?;
        oteryn_db::test_support::coin_chargeback_hold(&db.pool, seller).await?;
        let lookup = |key: &str| {
            matches!(
                key,
                "OTERYN_BAZAAR_MODERATION" | "OTERYN_BAZAAR_PROMOTIONS" | "OTERYN_WALLET_ENABLED"
            )
            .then(|| "true".to_owned())
        };
        let app = crate::moderation::web::configured_router_with(
            db.pool.clone(),
            &db.runtime,
            Reporting::from_lookup(&db.pool, &lookup),
        )
        .layer(Extension(oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.test".into()],
            ..Default::default()
        }));
        let response = app
            .oneshot(
                Request::post(format!("/en/account/bazaar/{}/promote", uid("20")))
                    .header(header::COOKIE, &owner)
                    .header(header::HOST, "portal.test")
                    .header(header::ORIGIN, "https://portal.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        [127, 0, 0, 1],
                        4000,
                    ))))
                    .body(Body::from(format!(
                        "_csrf={csrf}&id={}&fee_revision={fee}&amount=25",
                        Uuid::now_v7()
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 262_144).await?;
        assert!(String::from_utf8(body.to_vec())?.contains("Your account owes coins"));
        assert_eq!(promotion_effects(&db).await?, (0, 0, 100));
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_promotion_debits_the_wallet_once() -> Result<(), Box<dyn std::error::Error>> {
        use crate::moderation::PromotionLedger;

        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let seller = uid("11");
        let listing = uid("20");
        let csrf = "b".repeat(64);
        // Enrolment fences earlier sessions, so it comes before this one.
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true)")
            .bind(seller)
            .bind([0_u8; 32].as_slice())
            .execute(&db.pool)
            .await?;
        let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
        let fee = Uuid::now_v7();
        sqlx::query("INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason)
                     VALUES($1,$2,1000,250,0,25,'Qualified test fee')")
            .bind(fee).bind(seller).execute(&db.pool).await?;
        let build = |wallet: bool| {
            let lookup = |key: &str| {
                (matches!(key, "OTERYN_BAZAAR_MODERATION" | "OTERYN_BAZAAR_PROMOTIONS")
                    || (wallet && key == "OTERYN_WALLET_ENABLED"))
                    .then(|| "true".to_owned())
            };
            let reporting = Reporting::from_lookup(&db.pool, &lookup);
            db.runtime
                .browser_router_with(reporting.clone())
                .merge(crate::moderation::web::configured_router_with(
                    db.pool.clone(),
                    &db.runtime,
                    reporting,
                ))
                .layer(Extension(oteryn_web::csrf::CsrfConfig {
                    trusted_origins: vec!["https://portal.test".into()],
                    ..Default::default()
                }))
        };
        let app = build(true);
        let path = format!("/en/account/bazaar/{listing}/promote");
        let submit = |app: &Router, id: Uuid, amount: &str| {
            let app = app.clone();
            let request = Request::post(&path)
                .header(header::COOKIE, &owner)
                .header(header::HOST, "portal.test")
                .header(header::ORIGIN, "https://portal.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    4000,
                ))))
                .body(Body::from(format!(
                    "_csrf={csrf}&id={id}&fee_revision={fee}{amount}"
                )));
            async move {
                let response = app.oneshot(request?).await?;
                Ok::<_, Box<dyn std::error::Error>>(response.status())
            }
        };
        let id = Uuid::now_v7();

        // No step-up on this session: refused, and the link leads to step-up.
        assert_eq!(submit(&app, id, "&amount=25").await?, StatusCode::FORBIDDEN);
        let (_, page) = status_and_body(&app, &format!("/en/bazaar/{listing}"), &owner).await?;
        assert!(page.contains("href=\"/en/account/sudo\""));
        assert!(!page.contains(&format!("href=\"{path}\"")));
        sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '10 minutes'")
            .execute(&db.pool)
            .await?;
        // Disabled wallet, no coins, then bad input: nothing is written.
        assert_eq!(
            submit(&build(false), id, "&amount=25").await?,
            StatusCode::FORBIDDEN
        );
        assert_eq!(submit(&app, id, "&amount=25").await?, StatusCode::CONFLICT);
        assert_eq!(promotion_effects(&db).await?, (0, 0, 0));
        fund_seller(&db, 100).await?;
        assert_eq!(
            submit(&app, id, "").await?,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(submit(&app, id, "&amount=24").await?, StatusCode::CONFLICT);
        assert_eq!(promotion_effects(&db).await?, (0, 0, 100));
        assert_eq!(
            status_and_body(&app, &path, &owner).await?.0,
            StatusCode::OK
        );
        let detail = format!("/en/bazaar/{listing}");
        let link = format!("href=\"{path}\"");
        assert!(
            status_and_body(&app, &detail, &owner)
                .await?
                .1
                .contains(&link)
        );

        // A debit cannot exist without the promotion it pays for.
        let ledger = db.runtime.promotion_ledger(true);
        let mut tx = db.pool.begin().await?;
        assert!(matches!(
            ledger.debit(&mut tx, seller, 25, id).await,
            Err(crate::Error::Denied)
        ));
        tx.rollback().await?;

        let (first, second) = tokio::join!(
            submit(&app, id, "&amount=25"),
            submit(&app, id, "&amount=25")
        );
        assert_eq!(first?, StatusCode::SEE_OTHER);
        assert_eq!(second?, StatusCode::SEE_OTHER);
        assert_eq!(promotion_effects(&db).await?, (1, 1, 75));
        assert_eq!(submit(&app, id, "&amount=25").await?, StatusCode::SEE_OTHER);
        assert_eq!(
            submit(&app, Uuid::now_v7(), "&amount=25").await?,
            StatusCode::CONFLICT
        );
        let mut tx = db.pool.begin().await?;
        ledger.debit(&mut tx, seller, 25, id).await?;
        assert!(matches!(
            ledger.debit(&mut tx, seller, 24, id).await,
            Err(crate::Error::IdempotencyConflict)
        ));
        tx.commit().await?;
        assert_eq!(promotion_effects(&db).await?, (1, 1, 75));
        let body = status_and_body(&app, &detail, &owner).await?.1;
        assert!(body.contains("op-badge"));
        assert!(!body.contains(&link));
        sqlx::query(
            "INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason)
                     VALUES($1,1,$2,'staff suspended sale')",
        )
        .bind(listing)
        .bind(seller)
        .execute(&db.pool)
        .await?;
        let (status, body) = status_and_body(&app, &detail, &owner).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("op-badge"));
        sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await?;
        sqlx::query("UPDATE bazaar_listings SET created_at=now()-interval '1 day',ends_at=now()-interval '1 second' WHERE id=$1")
            .bind(listing).execute(&db.pool).await?;
        let (status, body) = status_and_body(&app, &detail, &owner).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("op-badge"));
        assert_eq!(promotion_effects(&db).await?, (1, 1, 75));
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn r2_configured_promotion_stays_unmounted_with_fee_and_flags()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let seller = uid("11");
        let listing = uid("20");
        let csrf = "b".repeat(64);
        let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
        let reporter = discovery_cookie(&db, uid("13"), &"a".repeat(64), &csrf).await?;
        let fee = Uuid::now_v7();
        sqlx::query("INSERT INTO bazaar_fee_revisions(id,actor,coin_bps,gold_bps,listing_fee,promotion_price,reason)
                     VALUES($1,$2,1000,250,0,25,'Qualified test fee')")
            .bind(fee).bind(seller).execute(&db.pool).await?;

        let app = crate::moderation::web::configured_router_from(
            db.pool.clone(),
            Some(db.runtime.clone()),
            &|_| Some("true".into()),
        )
        .layer(Extension(oteryn_web::csrf::CsrfConfig {
            trusted_origins: vec!["https://portal.test".into()],
            ..Default::default()
        }));
        let get = |path: String, cookie: &str| {
            Request::get(path)
                .header(header::COOKIE, cookie)
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    443,
                ))))
                .body(Body::empty())
        };
        let path = format!("/en/account/bazaar/{listing}/promote");
        for actor in [&owner, &reporter] {
            assert_eq!(
                app.clone()
                    .oneshot(get(path.clone(), actor)?)
                    .await?
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let promotions_off = crate::moderation::web::configured_router_from(
            db.pool.clone(),
            Some(db.runtime.clone()),
            &|key| (key == "OTERYN_BAZAAR_MODERATION").then(|| "true".to_owned()),
        );
        assert_eq!(
            promotions_off
                .oneshot(get(path.clone(), &owner)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone()
                .oneshot(get(format!("/en/bazaar/sellers/{seller}"), &owner)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        let missing_csrf = Request::post(&path)
            .header(header::COOKIE, &owner)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                443,
            ))))
            .header(header::HOST, "portal.test")
            .header(header::ORIGIN, "https://portal.test")
            .body(Body::empty())?;
        assert_eq!(
            app.clone().oneshot(missing_csrf).await?.status(),
            StatusCode::FORBIDDEN
        );
        let post = Request::post(path)
            .header(header::COOKIE, &owner)
            .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                443,
            ))))
            .header(header::HOST, "portal.test")
            .header(header::ORIGIN, "https://portal.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&id={}&fee_revision={fee}&amount=25",
                Uuid::now_v7()
            )))?;
        assert_eq!(
            app.clone().oneshot(post).await?.status(),
            StatusCode::FORBIDDEN
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM bazaar_promotions")
            .fetch_one(&db.pool)
            .await?;
        assert_eq!(count, 0);
        let report = get(format!("/en/account/bazaar/{listing}/report"), &reporter)?;
        assert_eq!(app.oneshot(report).await?.status(), StatusCode::OK);
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_configured_bazaar_report_requires_visible_foreign_listing()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let seller = uid("11");
        let reporter = uid("13");
        let csrf = "b".repeat(64);
        let account = discovery_cookie(&db, reporter, &"a".repeat(64), &csrf).await?;
        let owner = discovery_cookie(&db, seller, &"c".repeat(64), &csrf).await?;
        let lookup = |key: &str| (key == "OTERYN_BAZAAR_MODERATION").then(|| "true".to_owned());
        let configure = crate::moderation::web::configured_router_from;
        let app = configure(db.pool.clone(), Some(db.runtime.clone()), &lookup).layer(Extension(
            oteryn_web::csrf::CsrfConfig {
                trusted_origins: vec!["https://portal.test".into()],
                ..Default::default()
            },
        ));
        let path = format!("/en/account/bazaar/{listing}/report");
        let get_report = |cookie: &str| {
            Request::get(&path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
        };
        assert_eq!(
            app.clone().oneshot(get_report(&account)?).await?.status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone().oneshot(get_report(&owner)?).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            configure(db.pool.clone(), None, &lookup)
                .oneshot(get_report(&account)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            configure(db.pool.clone(), Some(db.runtime.clone()), &|_| None)
                .oneshot(get_report(&account)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND,
        );

        let id = Uuid::now_v7();
        let post_report = |lang: &str, cookie: &str, token: &str, id: Uuid, detail: &str| {
            let body = serde_urlencoded::to_string([
                ("_csrf", token),
                ("id", &id.to_string()),
                ("category", "fraud"),
                ("detail", detail),
            ])?;
            let request = Request::post(format!("/{lang}/account/bazaar/{listing}/report"))
                .header(header::COOKIE, cookie)
                .header(header::HOST, "portal.test")
                .header(header::ORIGIN, "https://portal.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))?;
            Ok::<_, Box<dyn std::error::Error>>(request)
        };
        let short = "Evidence for moderation";
        let detail = "證".repeat(1000);
        assert_eq!(
            app.clone()
                .oneshot(post_report("en", &owner, &csrf, id, short)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post_report("en", &account, "invalid", id, &detail)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        sqlx::query("INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason) VALUES($1,1,$2,'staff suspended sale')").bind(listing).bind(seller).execute(&db.pool).await?;
        assert_eq!(
            app.clone()
                .oneshot(post_report("en", &account, &csrf, id, short)?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        sqlx::query("DELETE FROM bazaar_moderation_holds WHERE listing_id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await?;
        for lang in ["en", "pl"] {
            assert_eq!(
                app.clone()
                    .oneshot(post_report(lang, &account, &csrf, id, &detail)?)
                    .await?
                    .status(),
                StatusCode::SEE_OTHER
            );
        }
        for (bad_detail, expected) in [
            ("證".repeat(1001), StatusCode::UNPROCESSABLE_ENTITY),
            ("證".repeat(2000), StatusCode::PAYLOAD_TOO_LARGE),
            (detail.clone(), StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post_report(
                        "en",
                        &account,
                        &csrf,
                        Uuid::now_v7(),
                        &bad_detail
                    )?)
                    .await?
                    .status(),
                expected
            );
        }
        let reports: Vec<(Uuid, Uuid, String, String)> = sqlx::query_as(
            "SELECT id,reporter,state,detail FROM bazaar_reports WHERE listing_id=$1",
        )
        .bind(listing)
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(reports, vec![(id, reporter, "pending".into(), detail)]);
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_discovery_rechecks_moderation_after_waiting_for_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let mut staff = db.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(64002)")
            .execute(&mut *staff)
            .await?;
        sqlx::query(
            "INSERT INTO bazaar_moderation_holds(listing_id,revision,actor,reason)
                      VALUES($1,1,$2,'staff suspended sale')",
        )
        .bind(listing)
        .bind(uid("11"))
        .execute(&mut *staff)
        .await?;
        let (pool, runtime) = (db.pool.clone(), db.runtime.clone());
        let request = tokio::spawn(async move {
            runtime
                .discovery()?
                .discovery_page(None, &SearchQuery::default(), None)
                .await
                .map_err(core_error)
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM pg_locks WHERE locktype='advisory' AND objid=64002 AND NOT granted)"
                ).fetch_one(&pool).await? {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await??;
        staff.commit().await?;
        let result = request.await??;
        assert!(result.listings.is_empty());
        assert!(result.next.is_none());
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_watch_waits_for_listing_before_taking_issuer()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let mut worker = db.pool.begin().await?;
        crate::locking::listing_gate(&mut worker).await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *worker)
            .await?;
        sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
            .bind(listing)
            .execute(&mut *worker)
            .await?;
        let (pool, runtime) = (db.pool.clone(), db.runtime.clone());
        let watch = tokio::spawn(async move {
            runtime
                .discovery()?
                .watch(uid("13"), listing, true)
                .await
                .map_err(core_error)
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))"
                ).bind(pid).fetch_one(&pool).await? {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await??;
        sqlx::query("SELECT singleton FROM bazaar_game_issuer WHERE singleton FOR UPDATE NOWAIT")
            .execute(&mut *worker)
            .await?;
        worker.commit().await?;
        watch.await??;
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_watched_discovery_scopes_candidates_before_publication_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let buyer = uid("13");
        db.runtime.discovery()?.watch(buyer, listing, true).await?;
        db.seed_unwatched_listings(listing, 10_000, 0).await?;
        let cookie = discovery_cookie(&db, buyer, &"b".repeat(64), &"c".repeat(64)).await?;
        let (status, body) = discovery_request(&db, "?tab=watched", Some(&cookie), None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("fixture-sword"));
        let (status, body) = discovery_request(&db, "?text=fixture-sword", None, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("fixture-sword"));
        let (status, body) = discovery_request(&db, "", None, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches("fixture-sword").count(), 1);
        let (status, body) = discovery_request(&db, "?page=1", None, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("fixture-sword"));
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_discovery_pages_published_auctions_with_stable_ties()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let mut expected = db.publish_items(PAGE_SIZE + 1).await?;
        expected.push(uid("20"));
        let first = "?sort=price_desc&price_min=10000";
        let (status, body) = discovery_request(&db, first, None, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.matches("fixture-sword").count(), PAGE_SIZE);
        for id in &expected[..PAGE_SIZE] {
            assert!(body.contains(&id.to_string()));
        }
        let anchor = expected[PAGE_SIZE - 1];
        assert!(body.contains(&format!("after={anchor}")));
        for suffix in [String::new(), format!("&after={anchor}")] {
            let (status, body) =
                discovery_request(&db, &format!("{first}&page=1{suffix}"), None, None).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.matches("fixture-sword").count(), 2);
            for id in &expected[PAGE_SIZE..] {
                assert!(body.contains(&id.to_string()));
            }
            for id in &expected[..PAGE_SIZE] {
                assert!(!body.contains(&id.to_string()));
            }
        }
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_discovery_next_survives_a_bid_moving_the_anchor()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listings = db.publish_items(PAGE_SIZE + 2).await?;
        let anchor = listings[PAGE_SIZE - 1];
        let buyer = uid("13");
        let challenger = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
             VALUES($1,'challenger@example.test','fixture','active','en',now())",
        )
        .bind(challenger)
        .execute(&db.pool)
        .await?;
        let mut tx = db.pool.begin().await?;
        for actor in [buyer, challenger] {
            sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
                .bind(actor)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "WITH credit AS (
                     INSERT INTO wallet_operations(id,kind,account_id,amount)
                     VALUES(uuidv7(),'adjustment',$1,20000) RETURNING id,account_id,amount
                 )
                 INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta)
                 SELECT uuidv7(),id,account_id,amount,0 FROM credit",
            ).bind(actor).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        let core = db.runtime.core(None);
        core.bid(anchor, buyer, 11000, &Uuid::now_v7().to_string())
            .await?;
        let deadline: OffsetDateTime =
            sqlx::query_scalar("SELECT clock_timestamp()+interval '1 minute'")
                .fetch_one(&db.pool)
                .await?;
        sqlx::query(
            "UPDATE bazaar_listings SET ends_at=$2,created_at=$2-interval '1 day' WHERE id=ANY($1)",
        )
        .bind(&listings)
        .bind(deadline)
        .execute(&db.pool)
        .await?;

        let mut next_queries = Vec::new();
        for sort in [
            "price_asc",
            "ending",
            "price_desc",
            "ending_desc",
            "newest",
            "oldest",
        ] {
            let (status, html) =
                discovery_request(&db, &format!("?sort={sort}&price_min=10001"), None, None)
                    .await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(html.matches("fixture-sword").count(), PAGE_SIZE);
            assert!(html.contains(&anchor.to_string()));
            let next = html
                .split_once("rel=\"next\" href=\"/en/bazaar/discovery")
                .and_then(|(_, href)| href.split_once('"'))
                .ok_or("missing Next link")?
                .0
                .replace("&#38;", "&");
            assert!(next.contains(&format!("&page=1&after={anchor}")), "{sort}");
            next_queries.push((sort, next));
        }
        let bid = core
            .bid(anchor, challenger, 12000, &Uuid::now_v7().to_string())
            .await?;
        assert!(bid.price > 10002);
        assert!(bid.ends_at > deadline + Duration::minutes(1));

        let mut wrong_results = Vec::new();
        for (sort, next) in &next_queries {
            let (status, html) = discovery_request(&db, next, None, None).await?;
            assert_eq!(status, StatusCode::OK, "{sort}");
            if html.matches("<article>").count() != 2
                || !listings[PAGE_SIZE..]
                    .iter()
                    .all(|id| html.contains(&format!("href=\"/en/bazaar/{id}\"")))
            {
                wrong_results.push(*sort);
            }
        }
        assert!(
            wrong_results.is_empty(),
            "Next returned the wrong listings for {wrong_results:?}"
        );

        sqlx::query("UPDATE bazaar_authority_assets SET cancel_requested=true WHERE listing_id=$1")
            .bind(anchor)
            .execute(&db.pool)
            .await?;
        let (status, html) = discovery_request(&db, &next_queries[0].1, None, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(html.matches("<article>").count(), 2);
        for id in &listings[PAGE_SIZE..] {
            assert!(html.contains(&format!("href=\"/en/bazaar/{id}\"")));
        }
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_history_cascades_have_sale_leading_indexes()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        for table in ["bazaar_history_watches", "bazaar_history_dismissals"] {
            let indexed: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT FROM pg_index i JOIN pg_attribute a
                      ON a.attrelid=i.indrelid AND a.attnum=i.indkey[0]
                    WHERE i.indrelid=to_regclass($1) AND a.attname='sale'
                      AND i.indisvalid AND i.indisready AND i.indpred IS NULL
                 )",
            )
            .bind(table)
            .fetch_one(&db.pool)
            .await?;
            assert!(
                indexed,
                "{table} needs a sale-leading index for cascading deletes"
            );
        }
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_discovery_filters_current_public_auctions()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let mut db = BrowserFixture::new().await;
        let (status, body) = discovery_request(
            &db,
            "?text=FIXTURE&kind=item&currency=coins&price_max=10000&sort=price_desc",
            None,
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("10000 Coins each"));
        assert!(!body.contains("differs by more than 25%"));
        assert!(body.contains("fixture-sword"));
        assert!(!body.contains(r#"name="_csrf""#));
        assert!(body.contains(r#"value="price_desc" selected"#));
        for query in [
            "?text=missing",
            "?price_max=9999",
            "?kind=character",
            "?with_bids=true",
            "?world=018f0000-0000-7000-8000-000000000012",
        ] {
            let (status, body) = discovery_request(&db, query, None, None).await?;
            assert_eq!(status, StatusCode::OK);
            assert!(!body.contains("fixture-sword"));
        }
        let (status, _) = discovery_request(&db, "?price_min=10&price_max=1", None, None).await?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        sqlx::query("UPDATE bazaar_listings SET created_at=now()-interval '1 day',ends_at=now()-interval '1 second'")
            .execute(&db.pool)
            .await?;
        let (_, body) = discovery_request(&db, "", None, None).await?;
        assert!(!body.contains("fixture-sword"));
        Arc::make_mut(&mut db.runtime.config)
            .authority
            .config
            .enabled = false;
        let (status, _) = discovery_request(&db, "", None, None).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_discovery_preferences_are_session_bound_and_recheck_visibility()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let csrf = "c".repeat(64);
        let seller = discovery_cookie(&db, uid("11"), &"a".repeat(64), &csrf).await?;
        let buyer_csrf = "d".repeat(64);
        let buyer = discovery_cookie(&db, uid("13"), &"b".repeat(64), &buyer_csrf).await?;
        let listing = uid("20");
        let watch = format!("_csrf={csrf}&action=watch&listing={listing}");
        let (status, _) = discovery_request(&db, "?tab=watched", None, None).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = discovery_request(&db, "", None, Some(&watch)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = discovery_request(&db, "", Some(&seller), Some("action=watch")).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = discovery_request(&db, "", Some(&seller), Some(&watch)).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let save = format!("_csrf={csrf}&action=save&name=Private+swords");
        let (status, _) = discovery_request(
            &db,
            "?text=fixture&sort=price_desc",
            Some(&seller),
            Some(&save),
        )
        .await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, body) = discovery_request(&db, "?tab=watched", Some(&seller), None).await?;
        assert!(body.contains("fixture-sword"));
        assert!(body.contains("Private swords"));
        assert!(body.contains("sort=price_desc"));
        let (_, body) = discovery_request(&db, "?tab=watched", Some(&buyer), None).await?;
        assert!(!body.contains("fixture-sword"));
        assert!(!body.contains("Private swords"));
        let (status, _) = discovery_request(&db, "", Some(&buyer), Some(&watch)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let buyer_delete = format!("_csrf={buyer_csrf}&action=delete&name=Private+swords");
        let (status, _) = discovery_request(&db, "", Some(&buyer), Some(&buyer_delete)).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, body) = discovery_request(&db, "", Some(&seller), None).await?;
        assert!(body.contains("Private swords"));

        let watermark: String = sqlx::query_scalar(
            "SELECT canonical_body FROM bazaar_game_projections WHERE kind='WATERMARK'",
        )
        .fetch_one(&db.pool)
        .await?;
        sqlx::query("DELETE FROM bazaar_game_projections WHERE kind='WATERMARK'")
            .execute(&db.pool)
            .await?;
        let (_, body) = discovery_request(&db, "?tab=watched", Some(&seller), None).await?;
        assert!(!body.contains("fixture-sword"));
        let buyer_watch = format!("_csrf={buyer_csrf}&action=watch&listing={listing}");
        let (status, _) = discovery_request(&db, "", Some(&buyer), Some(&buyer_watch)).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let mut tx = db.pool.begin().await?;
        let now = super::super::now(&mut tx).await?;
        Outbox {
            settings: Settings {
                preparation_enabled: true,
                game_enabled: false,
            },
        }
        .ingest(
            &mut tx,
            &db.runtime.authority().config.projection_authority,
            watermark.as_bytes(),
            now,
        )
        .await?;
        tx.commit().await?;
        let (_, body) = discovery_request(&db, "?tab=watched", Some(&seller), None).await?;
        assert!(body.contains("fixture-sword"));
        let mut tx = db.pool.begin().await?;
        for state in [State::AwaitingDelivery, State::Completed] {
            crate::lifecycle::write_listing(
                &mut tx,
                listing,
                crate::lifecycle::Event::Listing(state),
            )
            .await?;
        }
        tx.commit().await?;
        let (_, body) = discovery_request(&db, "", Some(&seller), None).await?;
        assert!(!body.contains(&listing.to_string()));
        let unwatch = format!("_csrf={csrf}&action=unwatch&listing={listing}");
        let (status, _) = discovery_request(&db, "", Some(&seller), Some(&unwatch)).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let delete = format!("_csrf={csrf}&action=delete&name=Private+swords");
        let (status, _) = discovery_request(&db, "", Some(&seller), Some(&delete)).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let (_, body) = discovery_request(&db, "", Some(&seller), None).await?;
        assert!(!body.contains("Private swords"));
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn malformed_catalogue_cursors_are_bad_requests() -> Result<(), Box<dyn std::error::Error>>
    {
        for before in [
            "unknown",
            "1:unknown",
            "invalid:019b0760-0000-7000-8000-000000000001",
        ] {
            let query = CatalogueQuery {
                before: Some(before.into()),
            };
            assert!(matches!(query.cursor(), Err(Error::Invalid)));
        }
        for (lang, message) in [
            (
                "en",
                "This request was refused. Check your account and the asset details.",
            ),
            (
                "pl",
                "Prośba została odrzucona. Sprawdź konto i dane obiektu.",
            ),
        ] {
            let response = invalid_catalogue_cursor(lang);
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(response.into_body(), 65536).await?;
            let html = std::str::from_utf8(&body)?;
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            assert!(html.contains(message));
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_bid_and_control_forms_keep_browser_locale()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            body::{Body, to_bytes},
            extract::FromRequest,
            http::Request,
        };

        let form = |body: String| {
            Request::post("/")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
        };
        let id = Uuid::now_v7();
        let bid = BrowserForm::<Bid>::from_request(
            form(format!(
                "request_id={id}&buyer_character_id={id}&maximum=bad"
            ))?,
            &(),
        )
        .await;
        let control =
            BrowserForm::<Control>::from_request(form("request_id=bad&action=resume".into())?, &())
                .await;
        let errors = [
            bid.err().ok_or("invalid bid form accepted")?,
            control.err().ok_or("invalid control form accepted")?,
        ];
        for (rejection, lang) in errors.into_iter().zip(["en", "pl"]) {
            let response = form_failure(lang, rejection);
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let body = to_bytes(response.into_body(), 262_144).await?;
            assert!(std::str::from_utf8(&body)?.contains(&translated(lang, "denied")));
            assert!(std::str::from_utf8(&body)?.contains(&translated(lang, "check-form")));
        }
        Ok(())
    }

    #[tokio::test]
    async fn postgres_elapsed_auction_leaves_catalogue_before_return()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let listing = uid("20");
        let app = db.runtime.browser_router();
        let path = format!("/en/bazaar/{listing}");
        assert_eq!(status_and_body(&app, &path, "").await?.0, StatusCode::OK);
        sqlx::query("UPDATE bazaar_listings SET ends_at=clock_timestamp() WHERE id=$1")
            .bind(listing)
            .execute(&db.pool)
            .await?;
        assert_eq!(
            status_and_body(&app, &path, "").await?.0,
            StatusCode::NOT_FOUND
        );
        let (status, catalogue) = status_and_body(&app, "/en/bazaar", "").await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!catalogue.contains(&listing.to_string()));
        let cookie = discovery_cookie(&db, uid("11"), &"b".repeat(64), &"c".repeat(64)).await?;
        let (status, seller) = status_and_body(&app, &path, &cookie).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(seller.contains("Bidding closed"));
        assert!(!seller.contains(r#"value="cancel""#));
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_private_card_headings_follow_page_language()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = oteryn_db::test_support::global_lock_guard().await?;
        let db = BrowserFixture::new().await;
        let mut tx = db.pool.begin().await?;
        crate::lifecycle::write_listing(
            &mut tx,
            uid("20"),
            crate::lifecycle::Event::Listing(State::Cancelled),
        )
        .await?;
        tx.commit().await?;
        for (kind, pl, en) in [
            ("item", "Przedmiot", "Item"),
            ("character", "Postać", "Character"),
        ] {
            sqlx::query("UPDATE bazaar_listings SET kind=$1::text::bazaar_kind")
                .bind(kind)
                .execute(&db.pool)
                .await?;
            for (lang, heading) in [("pl", pl), ("en", en)] {
                let mut page = Page::new(lang);
                page.cards = db
                    .runtime
                    .cards(lang, Some(uid("11")), None, true, None)
                    .await?
                    .0;
                assert!(page.render()?.contains(&format!(">{heading}</a></h2>")));
            }
        }
        db.end().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_terminal_history_cannot_hide_active_catalogue_candidate()
    -> Result<(), Box<dyn std::error::Error>> {
        let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
        let started = std::time::Instant::now();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
            .await?;
        oteryn_db::migrate(&pool).await?;
        let mut db = pool.acquire().await?;
        sqlx::raw_sql("CREATE TEMP TABLE bazaar_listings (LIKE public.bazaar_listings INCLUDING DEFAULTS); CREATE TEMP TABLE bazaar_authority_assets (LIKE public.bazaar_authority_assets INCLUDING DEFAULTS)").execute(&mut *db).await?;
        let active = Uuid::now_v7();
        for n in 0..101_i32 {
            let listing = if n == 0 { active } else { Uuid::now_v7() };
            sqlx::query("INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at,created_at) VALUES($1,$2,'item','auction','coins',100,false,CASE WHEN $3=0 THEN 'active'::bazaar_state ELSE 'completed'::bazaar_state END,now()+interval '1 day',now()+make_interval(secs=>$3))")
                .bind(listing).bind(Uuid::now_v7()).bind(n).execute(&mut *db).await?;
            sqlx::query("INSERT INTO bazaar_authority_assets(listing_id,request_id,world_id,seller_character_id,asset_id,expected_revision,session_hash,quantity,publication_consent,input_binding) VALUES($1,$1,$1,$1,$1,1,$2,1,true,'catalogue-test')").bind(listing).bind([1_u8;32].as_slice()).execute(&mut *db).await?;
        }
        let (page, next) = candidate_page(&mut db, None, None, false, None).await?;
        assert_eq!(page.len(), 1);
        assert!(next.is_empty());
        assert_eq!(page[0].id, active);
        sqlx::query("UPDATE bazaar_listings SET state='active'")
            .execute(&mut *db)
            .await?;
        let (page, next) = candidate_page(&mut db, None, None, false, None).await?;
        assert_eq!(page.len(), 50);
        let last = &page[49];
        assert_eq!(
            next,
            format!("{}:{}", last.created_at.unix_timestamp_nanos(), last.id)
        );
        let (second, _) =
            candidate_page(&mut db, None, None, false, Some((last.created_at, last.id))).await?;
        assert_eq!(second.len(), 50);
        assert!(
            !second
                .iter()
                .any(|row| page.iter().any(|first| first.id == row.id))
        );
        // The first row on page two has exactly 50 candidates behind it.
        let anchor = &second[0];
        let (full, next) = candidate_page(
            &mut db,
            None,
            None,
            false,
            Some((anchor.created_at, anchor.id)),
        )
        .await?;
        assert_eq!(full.len(), 50);
        assert!(next.is_empty());
        let last = &second[49];
        let (third, _) =
            candidate_page(&mut db, None, None, false, Some((last.created_at, last.id))).await?;
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].id, active);
        eprintln!(
            "postgres_terminal_history_cannot_hide_active_catalogue_candidate: {:?}",
            started.elapsed()
        );
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn r7_character_sale_finalizing_until_unlock() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    use crate::game::authority_tests::{BrowserFixture, uid};
    let db = BrowserFixture::new().await;
    sqlx::query("UPDATE bazaar_listings SET state='awaiting_delivery'")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE bazaar_listings SET state='completed',kind='character'")
        .execute(&db.pool)
        .await?;
    let (cards, _) = db
        .runtime
        .cards("en", Some(uid("11")), Some(uid("20")), true, None)
        .await?;
    assert_eq!(cards[0].state, "finalizing");
    db.end().await;
    Ok(())
}
