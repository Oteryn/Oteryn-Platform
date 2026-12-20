//! Browser checkout delegates all settlement to the verified provider boundary.
use super::*;

#[derive(Clone, Copy, Debug)]
pub enum CheckoutTransferability {
    Immediate,
    On(time::OffsetDateTime),
}

#[derive(Debug)]
pub struct Checkout {
    pub package: Package,
    /// Fluent status key, derived from persisted payment state.
    pub status: String,
    pub pending: bool,
    pub retry_delivery: bool,
    /// The payment adapter supplies the server-side quote for the selected method.
    pub transferability: CheckoutTransferability,
}
impl Checkout {
    /// A pending checkout without payment actions reports that it is awaiting payment.
    pub(super) fn status_key(&self, actions_enabled: bool) -> &str {
        if self.pending && !actions_enabled {
            "checkout-awaiting-payment"
        } else {
            &self.status
        }
    }
}
#[derive(Default, Deserialize)]
pub(super) struct CheckoutStatus {
    pub checkout: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutForm {
    #[serde(rename = "_csrf")]
    _csrf: String,
    action: String,
}
pub(super) async fn checkout_page(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path((lang, intent)): Path<(String, Uuid)>,
) -> Response {
    let l = match Locale::parse(&lang) {
        Ok(l) => l,
        Err(e) => return e.into_response(),
    };
    let a = match account(&s, &session, l).await {
        Ok(a) => a,
        Err(r) => return *r,
    };
    let mut p = Page::new(l, "checkout");
    p.shop_navigation = s.flags.shop;
    p.transfers_available = s.flags.transfers;
    p.csrf = match session.csrf_token().await {
        Ok(token) => token,
        Err(_) => return s.failure(l, Error::Unavailable),
    };
    match s.backend.checkout(a, intent, None).await {
        Ok(Some(c)) => {
            p.message = l.text(c.status_key(s.flags.shop && s.flags.top_ups));
            p.enabled = c.pending && s.flags.shop && s.flags.top_ups;
            p.retry_checkout =
                (s.flags.shop && s.flags.top_ups && c.retry_delivery).then_some(intent);
            p.checkout_price = l.currency(c.package.minor_units, &c.package.currency);
            if s.coin_maturity && p.enabled {
                p.checkout_quote = match c.transferability {
                    CheckoutTransferability::Immediate => l.text("transferable-immediately"),
                    CheckoutTransferability::On(date) => {
                        let mut args = FluentArgs::new();
                        args.set("date", l.maturity_date(date));
                        l.text_args("transferable-on", Some(&args))
                    }
                };
            }
            p.checkout = Some(c);
            p.operation = intent;
            oteryn_web::render(&p)
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => s.failure(l, e),
    }
}
pub(super) async fn checkout_post(
    State(s): State<Shop>,
    Extension(session): Extension<BrowserSession>,
    Path((lang, intent)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let (a, l) = match mutation(&s, &session, &lang, s.flags.shop && s.flags.top_ups).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let form: CheckoutForm = match parse(request).await {
        Ok(v) => v,
        Err(e) => return failure(l, e),
    };
    if !matches!(form.action.as_str(), "pay" | "reject" | "cancel") {
        return failure(l, Error::Invalid);
    }
    match s.backend.checkout(a, intent, Some(form.action)).await {
        Ok(Some(_)) => {
            Redirect::to(&format!("/{}/shop/coins?checkout={intent}", l.0)).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => failure(l, e),
    }
}
