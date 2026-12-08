//! Sales in the admin UI: orders with their refunds, and coupons.
//!
//! - **Orders** (`<admin>/orders`): the latest orders of every account, newest first,
//!   [`PAGE_SIZE`] a page, of one status if asked (`?status=`, `?before=` for older ones). An
//!   order's page (`<admin>/orders/<id>`) shows what it bought, its refunds and the codes it
//!   bought to give, and records a refund ([`refund`], [`refunds::refund`]): an amount up to
//!   what the payment has left (empty for a full refund: all of it), what becomes of what the
//!   order gave (taken back, kept, or shortened in proportion) and why. An order paid through a
//!   payment channel is refunded through it first (`crate::payments`): the refund is recorded
//!   once the channel confirms it, and the page lists the refunds the channel has not
//!   confirmed or refused. "Only record it" records a refund given back outside the channel;
//!   recording one moves no money.
//! - **Coupons** (`<admin>/coupons`): the configuration's coupons with their uses, the batches
//!   made in bulk with theirs, disabling and enabling a batch, the codes of a batch
//!   (`<admin>/coupons/<batch>`), and a form that makes a batch ([`create_coupons`]), as
//!   `gono-cloud coupons create` does.
//!
//! The pages are listed while some licence-only product is on sale on a server that issues
//! licences.

use std::{collections::HashMap, net::SocketAddr};

use axum::{
    Form,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use gono_server_core::{
    audit::Actor,
    codes,
    coupons::{self, Batch, NewBatch, Off, Terms},
    db,
    orders::{self, Order, Status},
    payment_refunds,
    refunds::{self, Effect, Refusal},
    sales, users,
};
use serde::Deserialize;

use super::{
    Admin, CsrfForm, Done, Session, admin, form_session, internal_error,
    pages::{self, CouponsPage, OrderPage, OrdersPage},
    see_other, session,
};
use crate::{
    app::AppState,
    client_ip::client_ip,
    files::account::{orders as account_orders, purchase::money},
    i18n::{Text, fill},
    payments::{Engine, RefundAsk, RefundDone, RefundError},
    web,
};

/// How many orders a page lists.
pub const PAGE_SIZE: i64 = 50;

/// Some licence-only product is on sale on a server that issues licences: the sales pages
/// are listed.
pub(super) fn offered(state: &AppState) -> bool {
    crate::files::account::products::offered(state)
        && state
            .products
            .licence_only()
            .any(|product| product.sale.is_some())
}

/// One order in the list.
#[derive(Debug, Clone)]
pub struct OrderRow {
    pub id: i64,
    pub when: String,
    /// The account's name and page, or `None` once it was deleted.
    pub account: Option<(String, String)>,
    pub what: String,
    pub amount: String,
    pub status: &'static str,
    pub paid: bool,
}

/// One refund of an order.
#[derive(Debug, Clone)]
pub struct RefundRow {
    pub when: String,
    pub amount: String,
    pub effect: &'static str,
    pub reason: String,
    /// Who recorded it: `admin`, `cli`, a channel.
    pub actor: String,
}

/// One status filter of the list.
#[derive(Debug, Clone)]
pub struct StatusLink {
    pub href: String,
    pub label: &'static str,
    pub current: bool,
}

/// The query of `GET <admin>/orders`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct OrdersQuery {
    #[serde(default)]
    status: String,
    #[serde(default)]
    before: Option<i64>,
}

/// `GET <admin>/orders`.
pub(super) async fn orders_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<OrdersQuery>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let status = Status::parse(&query.status);
    let orders = match orders::latest(&state.db, status, query.before, PAGE_SIZE).await {
        Ok(orders) => orders,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let accounts = match accounts(&state, &admin, &orders).await {
        Ok(accounts) => accounts,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let t = session.chrome.t;
    let filter = |status: Option<Status>| match status {
        Some(status) => format!("?status={}", status.as_str()),
        None => String::new(),
    };
    let older = (orders.len() == usize::try_from(PAGE_SIZE).unwrap_or(usize::MAX))
        .then(|| orders.last())
        .flatten()
        .map(|last| {
            let status = status.map_or(String::new(), |status| {
                format!("&status={}", status.as_str())
            });
            admin.url(&format!("/orders?before={}{status}", last.id))
        });
    let page = OrdersPage {
        chrome: session.chrome.clone(),
        frame: sales_frame(&admin, &session),
        offered: offered(&state),
        statuses: [None]
            .into_iter()
            .chain(Status::ALL.into_iter().map(Some))
            .map(|each| StatusLink {
                href: admin.url(&format!("/orders{}", filter(each))),
                label: each.map_or(t.a_orders_all, |each| account_orders::status(t, each)),
                current: each == status,
            })
            .collect(),
        orders: orders
            .iter()
            .map(|order| OrderRow {
                id: order.id,
                when: pages::time(order.created_at),
                account: accounts.get(&order.user_id).cloned(),
                what: account_orders::what(&state, t, t.lang(), order),
                amount: money(order.amount, &order.currency),
                status: account_orders::status(t, order.status),
                paid: order.status == Status::Paid,
            })
            .collect(),
        older,
    };
    web::render(StatusCode::OK, &page)
}

/// The names and admin pages of the accounts of `orders` that still exist.
async fn accounts(
    state: &AppState,
    admin: &Admin,
    orders: &[Order],
) -> gono_server_core::Result<HashMap<i64, (String, String)>> {
    let mut accounts = HashMap::new();
    for order in orders {
        if order.user_id < 0 || accounts.contains_key(&order.user_id) {
            continue;
        }
        if let Some(user) = users::by_id(&state.db, order.user_id).await? {
            let name = user.username.to_string();
            let href = admin.user_url(&name);
            accounts.insert(order.user_id, (name, href));
        }
    }
    Ok(accounts)
}

fn sales_frame(admin: &Admin, session: &Session) -> pages::Frame {
    let mut frame = admin.frame(session, false, false);
    frame.on_sales = true;
    frame
}

/// `GET <admin>/orders/<id>`.
pub(super) async fn order_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(done): Query<Done>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let notice = match done.done.as_deref() {
        Some("refunded") => Some(t.a_notice_refunded.to_owned()),
        Some("refund-asked") => Some(t.a_notice_refund_asked.to_owned()),
        _ => None,
    };
    render_order(&state, &admin, &session, id, notice, None, StatusCode::OK).await
}

/// The page of order `id`, answered with `status`.
async fn render_order(
    state: &AppState,
    admin: &Admin,
    session: &Session,
    id: i64,
    notice: Option<String>,
    error: Option<String>,
    status: StatusCode,
) -> Response {
    let t = session.chrome.t;
    let found = async {
        let Some(order) = orders::get(&state.db, id).await? else {
            return Ok(None);
        };
        let refunds = refunds::of_order(&state.db, id).await?;
        let (codes, codes_disabled) = codes::of_order(&state.db, id).await?;
        let accounts = accounts(state, admin, std::slice::from_ref(&order)).await?;
        let asked = payment_refunds::of_order(&state.db, id).await?;
        Ok::<_, gono_server_core::Error>(Some((
            order,
            refunds,
            codes,
            codes_disabled,
            accounts,
            asked,
        )))
    }
    .await;
    let (order, refunds, codes, codes_disabled, accounts, asked) = match found {
        Ok(Some(found)) => found,
        Ok(None) => {
            let page = web::Message::new(
                session.chrome.clone(),
                t.a_no_such_order,
                t.a_no_such_order,
                "",
            );
            return page.respond(StatusCode::NOT_FOUND);
        }
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let refunded: i64 = refunds.iter().map(|refund| refund.amount).sum();
    let left = order.amount - refunded;
    let mut facts = vec![
        (
            t.order_what,
            account_orders::what(state, t, t.lang(), &order),
        ),
        (
            t.order_status,
            account_orders::status(t, order.status).to_owned(),
        ),
        (t.order_placed, pages::time(order.created_at)),
        (t.a_order_channel, order.channel.clone()),
    ];
    if let Some(reference) = &order.channel_ref {
        facts.push((t.a_order_reference, reference.clone()));
    }
    facts.push((t.order_list, money(order.list_amount, &order.currency)));
    if let Some(coupon) = &order.coupon {
        facts.push((t.order_coupon, coupons::grouped(coupon)));
    }
    if order.credit > 0 {
        facts.push((t.order_credit, money(order.credit, &order.currency)));
    }
    facts.push((t.order_amount, money(order.amount, &order.currency)));
    if refunded > 0 {
        facts.push((t.a_order_refunded, money(refunded, &order.currency)));
    }
    if let Some(ends_at) = order.ends_at {
        facts.push((t.order_ends, pages::time(ends_at)));
    }
    let page = OrderPage {
        chrome: session.chrome.clone(),
        frame: sales_frame(admin, session),
        title: fill(t.order_title, &[&order.id.to_string()]),
        notice,
        error,
        account: accounts.get(&order.user_id).cloned(),
        account_deleted: order.user_id < 0,
        facts,
        refunds: refunds
            .iter()
            .map(|refund| RefundRow {
                when: pages::time(refund.created_at),
                amount: money(refund.amount, &refund.currency),
                effect: account_orders::effect(t, refund.effect),
                reason: refund.reason.clone(),
                actor: refund.actor.clone(),
            })
            .collect(),
        codes: codes
            .iter()
            .map(|code| {
                (
                    code.code.clone(),
                    code.redeemed_at.map_or_else(
                        || t.order_code_open.to_owned(),
                        |at| fill(t.order_code_redeemed, &[&pages::time(at)]),
                    ),
                )
            })
            .collect(),
        codes_disabled,
        refundable: order.status == Status::Paid,
        channel_refunds: asked
            .iter()
            .filter_map(|asked| {
                let amount = money(asked.amount, &asked.currency);
                let when = pages::time(asked.created_at);
                match asked.status {
                    payment_refunds::Status::Pending => {
                        Some(fill(t.a_refund_pending, &[&asked.channel, &when, &amount]))
                    }
                    payment_refunds::Status::Failed => Some(fill(
                        t.a_refund_failed,
                        &[&amount, &when, asked.message.as_deref().unwrap_or_default()],
                    )),
                    payment_refunds::Status::Done => None,
                }
            })
            .collect(),
        through_channel: through_channel(&order)
            .then(|| fill(t.a_refund_channel_note, &[&order.channel])),
        left: money(left, &order.currency),
        shrinkable: matches!(order.kind, orders::Kind::Plan | orders::Kind::Upgrade),
        action: admin.url(&format!("/orders/{}/refund", order.id)),
    };
    web::render(status, &page)
}

/// The form of `POST <admin>/orders/<id>/refund`.
#[derive(Deserialize)]
pub(super) struct RefundForm {
    #[serde(default)]
    csrf: String,
    /// "9.90"; empty for all the payment has left, which only a full refund may give.
    #[serde(default)]
    amount: String,
    /// `full`, `keep` or `shrink`.
    #[serde(default)]
    effect: String,
    #[serde(default)]
    reason: String,
    /// Only record it: given back outside the channel.
    #[serde(default)]
    record_only: String,
}

/// Whether `order` was paid through a payment channel, which refunds give the money back
/// through.
fn through_channel(order: &Order) -> bool {
    !order.is_free()
        && order
            .channel_ref
            .as_deref()
            .is_some_and(|reference| !reference.starts_with("free:"))
}

/// `POST <admin>/orders/<id>/refund`: refunds a paid order, through its payment channel
/// unless only recorded.
pub(super) async fn refund(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(form): Form<RefundForm>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let wrong = |error: &str| {
        render_order(
            &state,
            &admin,
            &session,
            id,
            None,
            Some(error.to_owned()),
            StatusCode::BAD_REQUEST,
        )
    };
    let Some(effect) = Effect::parse(form.effect.trim()) else {
        return wrong(t.a_err_refund_effect).await;
    };
    let reason = form.reason.trim();
    if reason.is_empty() {
        return wrong(t.a_err_refund_reason).await;
    }
    let amount = match form.amount.trim() {
        "" => None,
        "0" => Some(0),
        text => match sales::parse_price(text) {
            Ok(amount) => Some(amount),
            Err(_) => return wrong(t.a_err_refund_amount).await,
        },
    };
    let client = client_ip(peer.ip(), &headers, &state.trusted_proxies);
    let ask = RefundAsk {
        order_id: id,
        amount,
        effect,
        reason,
        actor: Actor::Admin,
        admin: Some(session.user.username.as_str()),
        client_ip: Some(client),
        record_only: !form.record_only.is_empty(),
    };
    let failed = match Engine::of(&state).refund(&ask).await {
        Ok(Ok(RefundDone::Recorded(recorded))) => {
            tracing::info!(
                by = %session.user.username,
                order = id,
                amount = recorded.amount,
                effect = effect.as_str(),
                "admin refunded an order"
            );
            return see_other(&admin.url(&format!("/orders/{id}?done=refunded")));
        }
        Ok(Ok(RefundDone::Pending(asked))) => {
            tracing::info!(
                by = %session.user.username,
                order = id,
                amount = asked.amount,
                channel = asked.channel,
                "admin asked the payment channel for a refund"
            );
            return see_other(&admin.url(&format!("/orders/{id}?done=refund-asked")));
        }
        Ok(Err(failed)) => failed,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let error = refund_error(t, &failed);
    render_order(
        &state,
        &admin,
        &session,
        id,
        None,
        Some(error),
        StatusCode::CONFLICT,
    )
    .await
}

/// Why a refund was not made, in words.
fn refund_error(t: &Text, failed: &RefundError) -> String {
    match failed {
        RefundError::Refused(refused) => match refused {
            Refusal::NotFound => t.a_no_such_order.to_owned(),
            Refusal::NotPaid => t.a_err_refund_not_paid.to_owned(),
            Refusal::Amount => t.a_err_refund_amount.to_owned(),
            Refusal::CannotShrink => t.a_err_refund_shrink.to_owned(),
            Refusal::UpgradeFirst(upgrade) => {
                fill(t.a_err_refund_upgrade_first, &[&upgrade.to_string()])
            }
            Refusal::TooLong => t.a_err_refund_reason.to_owned(),
        },
        RefundError::NoChannel(channel) => fill(t.a_err_refund_no_channel, &[channel]),
        RefundError::UnderWay => t.a_err_refund_under_way.to_owned(),
        RefundError::Channel(message) => fill(t.a_err_refund_channel, &[message]),
    }
}

/// One coupon of the configuration.
#[derive(Debug, Clone)]
pub struct ConfigCouponRow {
    /// What is typed.
    pub code: String,
    pub product: String,
    pub terms: String,
    pub uses: String,
}

/// One batch of coupons.
#[derive(Debug, Clone)]
pub struct CouponBatchRow {
    pub name: String,
    pub product: String,
    pub terms: String,
    /// "3 uses of 100 coupons".
    pub uses: String,
    pub made: String,
    pub disabled: Option<String>,
}

/// The coupons of one batch, on its page.
#[derive(Debug, Clone)]
pub struct BatchCodes {
    pub name: String,
    /// Each coupon, in groups, with how often it was used.
    pub codes: Vec<(String, i64)>,
}

/// The terms of a coupon, in words: "20% off · year, month · until 2027-01-31 · 100 uses,
/// 1 per account".
fn terms_text(t: &Text, terms: &Terms) -> String {
    let mut parts = vec![match terms.off {
        Off::Percent(percent) => fill(t.a_coupon_percent, &[&percent.to_string()]),
        Off::Amount(amount) => fill(
            t.a_coupon_amount,
            &[&money(
                amount,
                terms.currencies.first().map_or("", String::as_str),
            )],
        ),
    }];
    if !terms.plans.is_empty() {
        parts.push(terms.plans.join(", "));
    }
    if !terms.currencies.is_empty() {
        parts.push(terms.currencies.join(", "));
    }
    if let Some(starts) = terms.starts {
        parts.push(fill(t.a_coupon_from, &[&pages::time(starts)]));
    }
    if let Some(ends) = terms.ends {
        parts.push(fill(t.a_coupon_until, &[&pages::time(ends)]));
    }
    if let Some(uses) = terms.uses {
        parts.push(fill(t.a_coupon_uses, &[&uses.to_string()]));
    }
    if let Some(per_account) = terms.per_account {
        parts.push(fill(t.a_coupon_per_account, &[&per_account.to_string()]));
    }
    parts.join(" · ")
}

/// What the coupons page shows besides the lists.
#[derive(Default)]
struct Shown {
    notice: Option<String>,
    error: Option<String>,
    batch: Option<BatchCodes>,
}

/// The coupons page with `shown`, answered with `status`.
async fn render_coupons(
    state: &AppState,
    admin: &Admin,
    session: &Session,
    shown: Shown,
    status: StatusCode,
) -> Response {
    let t = session.chrome.t;
    let chinese = t.lang() == crate::i18n::Lang::Zh;
    let found = async {
        let batches = coupons::batches(&state.db).await?;
        let mut configured = Vec::new();
        for product in state.products.licence_only() {
            for coupon in &product.coupons {
                let uses = coupons::uses_of(&state.db, &product.slug, &coupon.id).await?;
                configured.push(ConfigCouponRow {
                    code: coupon.id.clone(),
                    product: product.name(chinese).to_owned(),
                    terms: terms_text(t, &coupon.terms()),
                    uses: uses.to_string(),
                });
            }
        }
        Ok::<_, gono_server_core::Error>((batches, configured))
    }
    .await;
    let (batches, configured) = match found {
        Ok(found) => found,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    let page = CouponsPage {
        chrome: session.chrome.clone(),
        frame: sales_frame(admin, session),
        notice: shown.notice,
        error: shown.error,
        configured,
        batches: batches
            .iter()
            .map(|batch| batch_row(state, t, batch, chinese))
            .collect(),
        batch: shown.batch,
        products: state
            .products
            .licence_only()
            .filter(|product| product.sale.is_some())
            .map(|product| (product.slug.clone(), product.name(chinese).to_owned()))
            .collect(),
    };
    web::render(status, &page)
}

fn batch_row(state: &AppState, t: &Text, batch: &Batch, chinese: bool) -> CouponBatchRow {
    CouponBatchRow {
        name: batch.name.clone(),
        product: state.products.name(&batch.product, chinese),
        terms: terms_text(t, &batch.terms),
        uses: fill(
            t.a_coupon_batch_uses,
            &[&batch.uses.to_string(), &batch.size.to_string()],
        ),
        made: fill(
            t.a_batch_made,
            &[&pages::date(batch.created_at), &batch.created_by],
        ),
        disabled: batch
            .disabled_at
            .map(|at| fill(t.a_batch_disabled_on, &[&pages::date(at)])),
    }
}

/// `GET <admin>/coupons`.
pub(super) async fn coupons_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(done): Query<Done>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let notice = match done.done.as_deref() {
        Some("disabled") => Some(t.a_notice_batch_disabled.to_owned()),
        Some("enabled") => Some(t.a_notice_batch_enabled.to_owned()),
        _ => None,
    };
    let shown = Shown {
        notice,
        ..Shown::default()
    };
    render_coupons(&state, &admin, &session, shown, StatusCode::OK).await
}

/// `GET <admin>/coupons/<batch>`: the coupons of a batch.
pub(super) async fn batch_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(done): Query<Done>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match session(&state, &admin, &headers).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let codes = match coupons::codes_of(&state.db, &name).await {
        Ok(codes) => codes,
        Err(err) => return internal_error(&session.chrome, &err),
    };
    if codes.is_empty() {
        let shown = Shown {
            error: Some(t.a_no_such_batch.to_owned()),
            ..Shown::default()
        };
        return render_coupons(&state, &admin, &session, shown, StatusCode::NOT_FOUND).await;
    }
    let shown = Shown {
        notice: (done.done.as_deref() == Some("created"))
            .then(|| fill(t.a_notice_coupons_created, &[&codes.len().to_string()])),
        batch: Some(BatchCodes {
            name,
            codes: codes
                .into_iter()
                .map(|(code, uses)| (coupons::grouped(&code), uses))
                .collect(),
        }),
        ..Shown::default()
    };
    render_coupons(&state, &admin, &session, shown, StatusCode::OK).await
}

/// The form of `POST <admin>/coupons`.
#[derive(Deserialize)]
pub(super) struct CouponsForm {
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    product: String,
    #[serde(default)]
    batch: String,
    #[serde(default)]
    count: String,
    /// "20%" or an amount, "5.00", in `currency`.
    #[serde(default)]
    off: String,
    #[serde(default)]
    currency: String,
    /// Plan IDs, separated by spaces or commas; empty for every plan.
    #[serde(default)]
    plans: String,
    #[serde(default)]
    uses: String,
    #[serde(default)]
    per_account: String,
    /// `2027-01-31T23:59:59+08:00`, or empty.
    #[serde(default)]
    ends: String,
}

/// The terms of a [`CouponsForm`], or what is wrong with it.
fn form_terms(t: &Text, form: &CouponsForm) -> Result<Terms, &'static str> {
    let off = form.off.trim();
    let currency = form.currency.trim().to_ascii_uppercase();
    let off = match off.strip_suffix('%') {
        Some(percent) => Off::Percent(percent.trim().parse().map_err(|_| t.a_err_coupon_off)?),
        None => Off::Amount(sales::parse_price(off).map_err(|_| t.a_err_coupon_off)?),
    };
    let number = |text: &str| -> Result<Option<i64>, &'static str> {
        match text.trim() {
            "" => Ok(None),
            text => text
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .map(Some)
                .ok_or(t.a_err_coupon_number),
        }
    };
    let ends = match form.ends.trim() {
        "" => None,
        text => Some(sales::parse_moment(text).ok_or(t.a_err_coupon_ends)?),
    };
    Ok(Terms {
        off,
        plans: form
            .plans
            .split([',', ' '])
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned)
            .collect(),
        currencies: if currency.is_empty() {
            Vec::new()
        } else {
            vec![currency]
        },
        uses: number(&form.uses)?,
        per_account: number(&form.per_account)?,
        starts: None,
        ends,
    })
}

/// `POST <admin>/coupons`: makes a batch of coupons, then shows them.
pub(super) async fn create_coupons(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CouponsForm>,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    let t = session.chrome.t;
    let wrong = |error: String| {
        let shown = Shown {
            error: Some(error),
            ..Shown::default()
        };
        render_coupons(&state, &admin, &session, shown, StatusCode::BAD_REQUEST)
    };
    let terms = match form_terms(t, &form) {
        Ok(terms) => terms,
        Err(error) => return wrong(error.to_owned()).await,
    };
    let Ok(count) = form.count.trim().parse::<u32>() else {
        return wrong(t.a_err_coupon_number.to_owned()).await;
    };
    let batch = form.batch.trim();
    let made = coupons::create(
        &state.db,
        &state.products,
        &NewBatch {
            product: form.product.trim(),
            batch,
            count,
            terms,
            actor: Actor::Admin,
        },
        db::unix_now(),
    )
    .await;
    match made {
        Ok(codes) => {
            tracing::info!(
                by = %session.user.username,
                batch,
                count = codes.len(),
                "admin made a batch of coupons"
            );
            see_other(&admin.url(&format!("/coupons/{batch}?done=created")))
        }
        Err(gono_server_core::Error::InvalidCoupon(reason)) => {
            wrong(fill(t.a_err_coupon_batch, &[reason])).await
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}

/// `POST <admin>/coupons/<batch>/disable`.
pub(super) async fn disable_coupons(
    state: State<AppState>,
    headers: HeaderMap,
    batch: Path<String>,
    form: Form<CsrfForm>,
) -> Response {
    set_disabled(state, headers, batch, form, true).await
}

/// `POST <admin>/coupons/<batch>/enable`.
pub(super) async fn enable_coupons(
    state: State<AppState>,
    headers: HeaderMap,
    batch: Path<String>,
    form: Form<CsrfForm>,
) -> Response {
    set_disabled(state, headers, batch, form, false).await
}

async fn set_disabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<CsrfForm>,
    disabled: bool,
) -> Response {
    let admin = match admin(&state) {
        Ok(admin) => admin,
        Err(halt) => return *halt,
    };
    let session = match form_session(&state, &admin, &headers, &form.csrf).await {
        Ok(session) => session,
        Err(halt) => return *halt,
    };
    match coupons::set_disabled(&state.db, &name, disabled, db::unix_now()).await {
        Ok(true) => {
            tracing::info!(
                by = %session.user.username,
                batch = %name,
                disabled,
                "admin changed a batch of coupons"
            );
            let done = if disabled { "disabled" } else { "enabled" };
            see_other(&admin.url(&format!("/coupons?done={done}")))
        }
        Ok(false) => {
            let shown = Shown {
                error: Some(session.chrome.t.a_no_such_batch.to_owned()),
                ..Shown::default()
            };
            render_coupons(&state, &admin, &session, shown, StatusCode::NOT_FOUND).await
        }
        Err(err) => internal_error(&session.chrome, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    fn form(off: &str, currency: &str, ends: &str) -> CouponsForm {
        CouponsForm {
            csrf: String::new(),
            product: "example-app".into(),
            batch: "b".into(),
            count: "1".into(),
            off: off.into(),
            currency: currency.into(),
            plans: "year, month".into(),
            uses: "10".into(),
            per_account: String::new(),
            ends: ends.into(),
        }
    }

    #[test]
    fn the_coupon_form_reads_percentages_amounts_and_ends() {
        let t = Lang::En.t();
        let terms = form_terms(t, &form("20%", "", "")).unwrap();
        assert_eq!(terms.off, Off::Percent(20));
        assert_eq!(terms.plans, ["year", "month"]);
        assert_eq!(terms.uses, Some(10));
        assert_eq!(terms.per_account, None);
        let terms = form_terms(t, &form("5.00", "cny", "2027-01-01T00:00:00+08:00")).unwrap();
        assert_eq!(terms.off, Off::Amount(500));
        assert_eq!(terms.currencies, ["CNY"]);
        assert_eq!(terms.ends, Some(1_798_732_800));
        assert!(form_terms(t, &form("five", "", "")).is_err());
        assert!(form_terms(t, &form("20%", "", "2027-01-01")).is_err());
    }
}
