//! Template T1 of Gono Cloud: a **subscription licence** (订阅许可证). An app's paid features
//! for a period on a number of devices: plans by the month, quarter or year of one or more
//! tiers, sold on the account pages and redeemed with codes, checked offline by the app with
//! licence tokens. The engine does all of that from the configuration (`gono-cloud.toml` next
//! to this crate); this plugin adds what a product usually wants on top, each part driven by
//! `[products.<slug>.settings]` and off unless set:
//!
//! - **Token fields by tier** (`licence-claims`): `[settings.claims.<tier>]` lists fields the
//!   licence tokens of that tier carry besides the engine's, such as `edition = "pro"` or
//!   `max_projects = 100`. The app reads them from its verified token.
//! - **No paying too far ahead** (`may-buy`): with `max_days_ahead`, an account whose plan runs
//!   longer than that from today cannot buy the same plan again yet. Upgrades and other plans
//!   are not held back.
//! - **A first-order bonus** (`adjust-grant`): with `first_order_days`, an account's first paid
//!   order adds that many days. It needs no state: the account's orders tell whether one was
//!   paid before.
//! - **A webhook** (`on-event`): with `webhook_url` (its host in `http_hosts`), every event of
//!   the product is posted there as JSON, signed with HMAC-SHA256 under the key `webhook` when
//!   the product has one (`X-Gono-Signature`, hex). A failure is retried by the server.
//! - **A licence page and a status endpoint** (`handle`): `/products/<slug>/x/` shows the
//!   signed-in account's plan, devices, orders and links to buy or redeem;
//!   `GET /gono/v1/products/<slug>/x/status` answers the app's device with its plan as JSON.
//!
//! Copy the directory, rename the crate, change what your product needs, then build it with
//! `cargo build --release --target wasm32-wasip2` and pin the component in the configuration
//! (`gono-cloud plugin check` prints its SHA-256). `docs/plugins.md` explains every hook.

use std::collections::BTreeMap;

use gono_plugin_sdk::encoding::hex_encode;
use gono_plugin_sdk::product::commerce::OrderStatus;
use gono_plugin_sdk::product::{
    Block, Button, ButtonAction, ButtonStyle, Claim, Event, EventKind, Grant, GrantSource, Licence,
    MemberEvent, MemberReason, NoticeKind, Principal, Product, Purchase, Request, Response,
    SeatEvent, SeatReason, Surface, Table, accounts, commerce, json, markdown, notice, page,
};
use gono_plugin_sdk::types::{AccountId, Method, OrderKind, Refusal};
use gono_plugin_sdk::{context, crypto, http, money, now, settings};
use serde::Deserialize;

/// Seconds of a day.
const DAY: i64 = 86_400;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Fields of licence tokens by tier: name and JSON value.
    pub claims: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// How far ahead of today an account may have paid and still buy its plan again, in days;
    /// 0 for no limit.
    pub max_days_ahead: u32,
    /// Days an account's first paid order adds; 0 for none.
    pub first_order_days: u32,
    /// Where every event is posted, if anywhere: an `https://` URL whose host is in
    /// `http_hosts`.
    pub webhook_url: Option<String>,
    /// A link to the product's help on the licence page.
    pub help_url: Option<String>,
}

fn load() -> Settings {
    match settings() {
        Ok(settings) => settings,
        Err(error) => {
            gono_plugin_sdk::warn!("the settings are not what the template reads: {error}");
            Settings::default()
        }
    }
}

/// Text in the language of the request or the account: English or Chinese.
fn say(zh: bool, en: &str, chinese: &str) -> String {
    if zh { chinese } else { en }.to_owned()
}

/// The claims of `tier` under `settings`.
pub fn claims_of(settings: &Settings, tier: &str) -> Vec<Claim> {
    settings
        .claims
        .get(tier)
        .map(|fields| {
            fields
                .iter()
                .map(|(name, value)| Claim {
                    name: name.clone(),
                    value: value.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether an account paid until `paid_until` is too far ahead at `now` to buy again.
pub fn too_far_ahead(max_days_ahead: u32, paid_until: i64, now: i64) -> bool {
    max_days_ahead > 0 && paid_until > now.saturating_add(i64::from(max_days_ahead) * DAY)
}

/// `YYYY-MM-DD` of UNIX seconds, in UTC.
pub fn date(secs: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = secs.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// What an event says, as the webhook posts it.
pub fn event_json(event: &Event) -> serde_json::Value {
    let mut body = serde_json::json!({
        "id": event.id,
        "account": event.account,
        "at": event.at,
    });
    let (kind, facts) = match &event.kind {
        EventKind::OrderPaid(paid) => (
            "order.paid",
            serde_json::json!({
                "order": paid.order,
                "number": paid.number,
                "order_kind": order_kind(&paid.kind),
                "plan": paid.plan,
                "quantity": paid.quantity,
                "amount": paid.price.amount,
                "currency": paid.price.currency,
                "channel": paid.channel,
            }),
        ),
        EventKind::OrderRefunded(refunded) => (
            "order.refunded",
            serde_json::json!({
                "order": refunded.order,
                "number": refunded.number,
                "amount": refunded.refund.amount,
                "currency": refunded.refund.currency,
                "full": refunded.full,
            }),
        ),
        EventKind::EntitlementGranted(granted) => (
            "entitlement.granted",
            serde_json::json!({
                "plan": granted.plan,
                "tier": granted.tier,
                "reference": granted.reference,
                "paid_until": granted.paid_until,
                "seats": granted.seats,
            }),
        ),
        EventKind::EntitlementEnding(end) => (
            "entitlement.ending",
            serde_json::json!({ "paid_until": end.paid_until }),
        ),
        EventKind::EntitlementLapsed(end) => (
            "entitlement.lapsed",
            serde_json::json!({ "paid_until": end.paid_until }),
        ),
        EventKind::MandateCreated(mandate) => (
            "mandate.created",
            serde_json::json!({ "mandate": mandate.mandate, "plan": mandate.plan }),
        ),
        EventKind::MandateCancelled(mandate) => (
            "mandate.cancelled",
            serde_json::json!({ "mandate": mandate.mandate, "plan": mandate.plan }),
        ),
        EventKind::MandateChargeFailed(failed) => (
            "mandate.charge_failed",
            serde_json::json!({ "mandate": failed.mandate, "reason": failed.reason }),
        ),
        EventKind::DeviceRegistered(device) => (
            "device.registered",
            serde_json::json!({ "device": device.device }),
        ),
        EventKind::DeviceRemoved(device) => (
            "device.removed",
            serde_json::json!({ "device": device.device }),
        ),
        EventKind::AccountDeleting => ("account.deleting", serde_json::json!({})),
        EventKind::AccountDeleted => ("account.deleted", serde_json::json!({})),
        EventKind::CreditsLow(low) => (
            "credits.low",
            serde_json::json!({
                "balance": low.balance.amount,
                "currency": low.balance.currency,
            }),
        ),
        EventKind::BillIssued(bill) => (
            "bill.issued",
            serde_json::json!({
                "number": bill.number,
                "amount": bill.amount.amount,
                "currency": bill.amount.currency,
                "due_at": bill.due_at,
            }),
        ),
        EventKind::BillOverdue(bill) => (
            "bill.overdue",
            serde_json::json!({
                "number": bill.number,
                "amount": bill.amount.amount,
                "currency": bill.amount.currency,
            }),
        ),
        EventKind::MemberJoined(member) => ("member.joined", member_json(member)),
        EventKind::MemberLeft(member) => ("member.left", member_json(member)),
        EventKind::SeatAssigned(seat) => ("seat.assigned", seat_json(seat)),
        EventKind::SeatRemoved(seat) => ("seat.removed", seat_json(seat)),
        // An event of a later server: posted by its name, its facts as the server gave them.
        EventKind::Other(other) => (
            other.name.as_str(),
            serde_json::from_str(&other.data).unwrap_or_default(),
        ),
    };
    body["kind"] = kind.into();
    body["facts"] = facts;
    body
}

/// What an order paid for, as the server names it.
fn order_kind(kind: &OrderKind) -> &str {
    match kind {
        OrderKind::Plan => "plan",
        OrderKind::Upgrade => "upgrade",
        OrderKind::Seats => "seats",
        OrderKind::Codes => "codes",
        OrderKind::Credits => "credits",
        OrderKind::Bill => "bill",
        OrderKind::Other(other) => &other.name,
    }
}

/// The facts of `member.joined` and `member.left`, with the reasons as the server names them.
fn member_json(member: &MemberEvent) -> serde_json::Value {
    let reason = match &member.reason {
        MemberReason::Invited => "invited",
        MemberReason::Payer => "payer",
        MemberReason::Left => "left",
        MemberReason::Removed => "removed",
        MemberReason::Dissolved => "dissolved",
        // A reason of a later server, by its name.
        MemberReason::Other(other) => &other.name,
    };
    serde_json::json!({
        "organization": member.organization,
        "name": member.name,
        "reason": reason,
    })
}

/// The facts of `seat.assigned` and `seat.removed`.
fn seat_json(seat: &SeatEvent) -> serde_json::Value {
    let reason = match &seat.reason {
        SeatReason::Assigned => "assigned",
        SeatReason::Renewed => "renewed",
        SeatReason::TakenBack => "taken_back",
        SeatReason::Left => "left",
        SeatReason::Removed => "removed",
        SeatReason::Reduced => "reduced",
        SeatReason::Lapsed => "lapsed",
        SeatReason::Dissolved => "dissolved",
        SeatReason::Other(other) => &other.name,
    };
    serde_json::json!({
        "organization": seat.organization,
        "name": seat.name,
        "product": seat.product,
        "tier": seat.tier,
        "reason": reason,
    })
}

struct SubscriptionLicence;

impl Product for SubscriptionLicence {
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        let settings = load();
        if settings.max_days_ahead == 0 {
            return Ok(());
        }
        let Some(entitlement) = commerce::get_entitlement(purchase.account) else {
            return Ok(());
        };
        if entitlement.plan != purchase.plan
            || !too_far_ahead(settings.max_days_ahead, entitlement.paid_until, now())
        {
            return Ok(());
        }
        let zh = accounts::get(purchase.account).is_some_and(|account| account.language == "zh");
        Err(Refusal {
            code: "paid-ahead".into(),
            message: say(
                zh,
                &format!(
                    "Your plan runs until {}: buy it again closer to then.",
                    date(entitlement.paid_until)
                ),
                &format!(
                    "当前周期到 {} 结束，请临近到期时再购买。",
                    date(entitlement.paid_until)
                ),
            ),
        })
    }

    fn adjust_grant(mut grant: Grant) -> Grant {
        let days = load().first_order_days;
        if days == 0 || grant.source != GrantSource::Order {
            return grant;
        }
        // The order being paid is pending still: any other paid one makes this not the first.
        let paid_before = commerce::orders(grant.account).iter().any(|order| {
            matches!(order.status, OrderStatus::Paid | OrderStatus::Refunded)
                && order.id.to_string() != grant.reference
        });
        if !paid_before {
            grant.days = grant.days.saturating_add(days);
            grant.note = Some(format!("first order: {days} more days"));
        }
        grant
    }

    fn licence_claims(licence: Licence) -> Vec<Claim> {
        let settings = load();
        claims_of(&settings, &licence.entitlement.tier)
    }

    fn on_event(event: Event) -> Result<(), String> {
        let Some(url) = load().webhook_url else {
            return Ok(());
        };
        let body = event_json(&event).to_string().into_bytes();
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-gono-event".to_owned(), event.id.to_string()),
        ];
        // Signed when the product has a key named `webhook`.
        if let Ok(mac) = crypto::hmac_sha256(&crypto::Secret::Named("webhook".into()), &body) {
            headers.push(("x-gono-signature".to_owned(), hex_encode(&mac)));
        }
        let response = http::send(&http::Request {
            method: Method::Post,
            url,
            headers,
            body,
            extra: String::new(),
        })
        .map_err(|error| format!("the webhook failed: {error:?}"))?;
        if (200..300).contains(&response.status) {
            Ok(())
        } else {
            Err(format!("the webhook answered {}", response.status))
        }
    }

    fn handle(request: Request) -> Response {
        let zh = request.language == "zh";
        match (request.surface, request.method, request.path.as_str()) {
            (Surface::Web, Method::Get | Method::Head, "") => match request.principal {
                Principal::Visitor(account) => licence_page(account, zh),
                _ => page(
                    say(zh, "Your licence", "我的许可证"),
                    vec![
                        notice(
                            NoticeKind::Info,
                            say(zh, "Sign in to see your licence.", "登录后查看你的许可证。"),
                        ),
                        Block::Button(Button {
                            label: say(zh, "Sign in", "登录"),
                            action: ButtonAction::Link("/login".into()),
                            style: ButtonStyle::Primary,
                        }),
                    ],
                ),
            },
            (Surface::Api, Method::Get, "status") => match request.principal {
                Principal::Device(device) => {
                    let entitlement = commerce::get_entitlement(device.account);
                    json(
                        200,
                        &serde_json::json!({
                            "plan": entitlement.as_ref().map(|e| &e.plan),
                            "tier": entitlement.as_ref().map(|e| &e.tier),
                            "paid_until": entitlement.as_ref().map(|e| e.paid_until),
                            "seats": entitlement.as_ref().map(|e| e.seats),
                            "active": entitlement.as_ref().is_some_and(|e| e.paid_until > now()),
                        }),
                    )
                }
                _ => json(401, &serde_json::json!({ "error": "unauthorized" })),
            },
            _ => Response::NotFound,
        }
    }
}

/// The signed-in account's licence.
fn licence_page(account: AccountId, zh: bool) -> Response {
    let slug = context::id();
    let settings = load();
    let mut blocks = Vec::new();
    match commerce::get_entitlement(account) {
        Some(entitlement) if entitlement.paid_until > now() => blocks.push(markdown(say(
            zh,
            &format!(
                "Plan **{}** ({}), paid until **{}**, on up to {} devices at once.",
                entitlement.plan,
                entitlement.tier,
                date(entitlement.paid_until),
                entitlement.seats
            ),
            &format!(
                "周期 **{}**（{}），有效期至 **{}**，最多同时 {} 台设备。",
                entitlement.plan,
                entitlement.tier,
                date(entitlement.paid_until),
                entitlement.seats
            ),
        ))),
        Some(entitlement) => blocks.push(notice(
            NoticeKind::Warning,
            say(
                zh,
                &format!("Your plan ended on {}.", date(entitlement.paid_until)),
                &format!("你的周期已于 {} 结束。", date(entitlement.paid_until)),
            ),
        )),
        None => blocks.push(notice(
            NoticeKind::Info,
            say(
                zh,
                "You have no plan of this product yet.",
                "你还没有这个产品的周期。",
            ),
        )),
    }
    let orders = commerce::orders(account);
    if !orders.is_empty() {
        blocks.push(Block::Table(Table {
            head: vec![
                say(zh, "Order", "订单"),
                say(zh, "Plan", "周期"),
                say(zh, "Amount", "金额"),
                say(zh, "Date", "日期"),
            ],
            rows: orders
                .iter()
                .filter(|order| matches!(order.status, OrderStatus::Paid | OrderStatus::Refunded))
                .take(20)
                .map(|order| {
                    vec![
                        order.number.clone(),
                        order.plan.clone(),
                        format!(
                            "{} {}",
                            money::format(order.price.amount),
                            order.price.currency
                        ),
                        date(order.created),
                    ]
                })
                .collect(),
        }));
    }
    blocks.push(Block::Button(Button {
        label: say(zh, "Buy or renew", "购买或续费"),
        action: ButtonAction::Link(format!("/account/purchase/{slug}")),
        style: ButtonStyle::Primary,
    }));
    blocks.push(Block::Button(Button {
        label: say(
            zh,
            "Redeem a code or manage devices",
            "兑换激活码或管理设备",
        ),
        action: ButtonAction::Link("/account/products".into()),
        style: ButtonStyle::Secondary,
    }));
    if let Some(help) = settings.help_url {
        blocks.push(Block::Button(Button {
            label: say(zh, "Help", "帮助"),
            action: ButtonAction::Link(help),
            style: ButtonStyle::Secondary,
        }));
    }
    page(say(zh, "Your licence", "我的许可证"), blocks)
}

// The hooks it overrides; the server leaves `redeem` and `redeem-foreign` to the engine.
gono_plugin_sdk::export_product!(
    SubscriptionLicence,
    hooks: [may_buy, adjust_grant, licence_claims, on_event, handle]
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_utc_days() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_800_000_000), "2027-01-15");
        assert_eq!(date(951_782_400), "2000-02-29");
    }

    #[test]
    fn claims_come_by_tier() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "claims": {"pro": {"edition": "pro", "max_projects": 100}},
        }))
        .unwrap();
        let claims = claims_of(&settings, "pro");
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].name, "edition");
        assert_eq!(claims[0].value, "\"pro\"");
        assert_eq!(claims[1].value, "100");
        assert!(claims_of(&settings, "basic").is_empty());
    }

    #[test]
    fn paying_ahead_has_a_limit_when_set() {
        let now = 1_800_000_000;
        assert!(!too_far_ahead(0, now + 1000 * DAY, now));
        assert!(!too_far_ahead(400, now + 400 * DAY, now));
        assert!(too_far_ahead(400, now + 401 * DAY, now));
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"max_day": 3})).is_err());
    }
}
