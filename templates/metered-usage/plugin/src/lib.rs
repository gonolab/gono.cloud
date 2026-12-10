//! Template T5 of Gono Cloud: **metered usage** (按量计费 / 预付点数). Usage by the meter, paid
//! from prepaid credits or on monthly bills. The engine does all of that from the configuration
//! (`gono-cloud.toml` next to this crate), and mails the account when its credits run low or a
//! bill is issued or overdue. So the plugin is optional. This sample tells the operator as well
//! (`on-event`), driven by `[products.<slug>.settings]` and off unless set:
//!
//! - **Billing alerts**: with `alert_url` (its host in `http_hosts`), the events `credits-low`,
//!   `bill-issued` and `bill-overdue` of the product are posted there as JSON: the facts, the
//!   account as `accounts.get` names it (an organization's bills are its holder's, named
//!   `org-<id>-...` with the organization's name for display), and a line of `text` for people,
//!   in `alert_language` (`en`, the default, or `zh`). `alert_kinds` limits the kinds posted, by
//!   the names of the alert's `kind` (`credits.low`, `bill.issued`, `bill.overdue`), such as
//!   `["bill.overdue"]`. Posts are signed with HMAC-SHA256 under the key `alerts` when the
//!   product has one (`X-Gono-Signature`, hex), so the receiver (an operations system, or a small
//!   relay into a team chat) knows they are the server's. Settings hold no secrets, so a chat
//!   robot whose URL carries its key is reached through such a relay, not named here.
//!
//! A post the receiver does not take (an answer other than 2xx) fails the event, and the server
//! tries it again later. The plugin keeps no state: an event delivered twice is posted twice
//! with the same `id` (`X-Gono-Event`). Copy the directory, rename the crate, change what your
//! product needs, then build it with `cargo build --release --target wasm32-wasip2` and pin the
//! component in the configuration (`gono-cloud plugin check` prints its SHA-256).
//! `docs/plugins.md` explains every hook.

use gono_plugin_sdk::encoding::hex_encode;
use gono_plugin_sdk::product::{Event, EventKind, Product, accounts};
use gono_plugin_sdk::types::{Method, Money};
use gono_plugin_sdk::{context, crypto, http, money, settings};
use serde::Deserialize;

/// Seconds of a day.
const DAY: i64 = 86_400;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Where the alerts go, if anywhere: an `https://` URL whose host is in `http_hosts`.
    pub alert_url: Option<String>,
    /// The kinds posted (`credits.low`, `bill.issued`, `bill.overdue`); all three when empty.
    pub alert_kinds: Vec<String>,
    /// The language of `text`: `en` or `zh`.
    pub alert_language: Option<String>,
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

fn amount(money: &Money) -> String {
    format!("{} {}", money::format(money.amount), money.currency)
}

/// The kind of a billing event as the alert names it, and its facts; `None` for any other
/// event.
pub fn billing(kind: &EventKind) -> Option<(&'static str, serde_json::Value)> {
    Some(match kind {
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
        _ => return None,
    })
}

/// The alert's line about `who`, of a billing event of `product`; `None` for any other event.
pub fn text(product: &str, who: &str, kind: &EventKind, zh: bool) -> Option<String> {
    Some(match (kind, zh) {
        (EventKind::CreditsLow(low), false) => format!(
            "{product}: {who} is low on credits, {} left.",
            amount(&low.balance)
        ),
        (EventKind::CreditsLow(low), true) => {
            format!(
                "{product}：{who} 的余额不足，剩余 {}。",
                amount(&low.balance)
            )
        }
        (EventKind::BillIssued(bill), false) => format!(
            "{product}: bill {} of {who} for {} was issued, due {}.",
            bill.number,
            amount(&bill.amount),
            date(bill.due_at)
        ),
        (EventKind::BillIssued(bill), true) => format!(
            "{product}：{who} 的账单 {} 已出，金额 {}，{} 前支付。",
            bill.number,
            amount(&bill.amount),
            date(bill.due_at)
        ),
        (EventKind::BillOverdue(bill), false) => format!(
            "{product}: bill {} of {who} for {} is overdue; its metered services fell to the free \
             tier.",
            bill.number,
            amount(&bill.amount)
        ),
        (EventKind::BillOverdue(bill), true) => format!(
            "{product}：{who} 的账单 {}（{}）已逾期，按量服务已降到免费档。",
            bill.number,
            amount(&bill.amount)
        ),
        _ => return None,
    })
}

/// The account as the alert's text names it: `Display Name (username)`, or the username alone,
/// or its id once it is gone.
pub fn who(id: i64, account: Option<&accounts::Account>) -> String {
    match account {
        Some(account) if account.display_name.is_empty() => account.username.clone(),
        Some(account) => format!("{} ({})", account.display_name, account.username),
        None => format!("account {id}"),
    }
}

/// The alert of `event` of `product`, with the account as `accounts.get` gave it; `None` for an
/// event that is no billing event.
pub fn alert(
    product: &str,
    event: &Event,
    account: Option<&accounts::Account>,
    zh: bool,
) -> Option<serde_json::Value> {
    let (kind, facts) = billing(&event.kind)?;
    let line = text(product, &who(event.account, account), &event.kind, zh)?;
    Some(serde_json::json!({
        "id": event.id,
        "at": event.at,
        "kind": kind,
        "product": product,
        "account": {
            "id": event.account,
            "username": account.map(|account| account.username.as_str()),
            "display_name": account.map(|account| account.display_name.as_str()),
        },
        "facts": facts,
        "text": line,
    }))
}

struct MeteredUsage;

impl Product for MeteredUsage {
    fn on_event(event: Event) -> Result<(), String> {
        let settings = load();
        let Some(url) = settings.alert_url else {
            return Ok(());
        };
        let Some((kind, _)) = billing(&event.kind) else {
            return Ok(());
        };
        if !settings.alert_kinds.is_empty() && !settings.alert_kinds.iter().any(|k| k == kind) {
            return Ok(());
        }
        let zh = settings.alert_language.as_deref() == Some("zh");
        let account = accounts::get(event.account);
        let Some(body) = alert(&context::id(), &event, account.as_ref(), zh) else {
            return Ok(());
        };
        let body = body.to_string().into_bytes();
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-gono-event".to_owned(), event.id.to_string()),
        ];
        // Signed when the product has a key named `alerts`.
        if let Ok(mac) = crypto::hmac_sha256(&crypto::Secret::Named("alerts".into()), &body) {
            headers.push(("x-gono-signature".to_owned(), hex_encode(&mac)));
        }
        let response = http::send(&http::Request {
            method: Method::Post,
            url,
            headers,
            body,
            extra: String::new(),
        })
        .map_err(|error| format!("the alert failed: {error:?}"))?;
        if (200..300).contains(&response.status) {
            Ok(())
        } else {
            Err(format!("the alert's receiver answered {}", response.status))
        }
    }
}

// The hooks it overrides: the server calls only these, and queues the product's events because
// `on_event` is one of them.
gono_plugin_sdk::export_product!(MeteredUsage, hooks: [on_event]);

#[cfg(test)]
mod tests {
    use super::*;
    use gono_plugin_sdk::product::{BillIssued, CreditsLow};

    fn cny(amount: i64) -> Money {
        Money {
            amount,
            currency: "CNY".into(),
        }
    }

    #[test]
    fn billing_events_make_a_line() {
        let low = EventKind::CreditsLow(CreditsLow { balance: cny(320) });
        assert_eq!(
            text("my-cloud", "alice", &low, false).as_deref(),
            Some("my-cloud: alice is low on credits, 3.20 CNY left.")
        );
        let issued = EventKind::BillIssued(BillIssued {
            number: "B-7".into(),
            amount: cny(12_345),
            due_at: 1_800_000_000,
        });
        assert_eq!(
            text("my-cloud", "Acme (org-7-abc)", &issued, true).as_deref(),
            Some(
                "my-cloud：Acme (org-7-abc) 的账单 B-7 已出，金额 123.45 CNY，2027-01-15 前支付。"
            )
        );
        assert_eq!(billing(&issued).unwrap().0, "bill.issued");
        assert!(billing(&EventKind::AccountDeleted).is_none());
        assert_eq!(
            text("my-cloud", "alice", &EventKind::AccountDeleted, false),
            None
        );
    }

    #[test]
    fn accounts_are_named_for_people() {
        let account = |display_name: &str| accounts::Account {
            id: 9,
            username: "org-7-abcdefgh".into(),
            display_name: display_name.into(),
            created: 0,
            has_email: false,
            language: "en".into(),
            organization: None,
            extra: String::new(),
        };
        assert_eq!(who(9, Some(&account("Acme"))), "Acme (org-7-abcdefgh)");
        assert_eq!(who(9, Some(&account(""))), "org-7-abcdefgh");
        assert_eq!(who(9, None), "account 9");
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"url": "x"})).is_err());
    }
}
