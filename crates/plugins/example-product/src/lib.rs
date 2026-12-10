//! An example product plugin (`world product`), for authors to start from and for the host's
//! tests. Configure it as
//!
//! ```toml
//! [products.example-app]
//! plugin = "plugins/gono_plugin_example_product.wasm"
//! plugin_sha256 = "..."          # gono-cloud plugin check prints it
//! ```
//!
//! with settings such as `{"features": {"pro": ["sync", "files"]}, "bonus_percent": 10}` and a
//! key named `partner` (a secret) for partner codes. What it shows:
//!
//! - `may-buy`: a lifetime plan once per account (`commerce.get-entitlement`).
//! - `adjust-grant`: a note on grants from codes.
//! - `licence-claims`: a `features` claim from the settings, by the tier of the entitlement the
//!   token licenses (none for a tier the settings leave out).
//! - `redeem-foreign`: partner codes `P-<plan>-<serial>-<mac>`, checked with HMAC-SHA256 under
//!   the named key `partner` and used once (`store.add`).
//! - `on-event`: counts each account's paid orders in the store, idempotent on the event ID.
//! - `top-up-bonus`: `bonus_percent` of the credits of each top-up for free.
//! - `handle`: a page with widgets and a feedback form on the web, a JSON status for devices
//!   with the tier, the organization holding the account (`accounts.get`) and its storage
//!   (`accounts.get-storage`).

use std::collections::BTreeMap;

use gono_plugin_sdk::encoding::hex_encode;
use gono_plugin_sdk::product::{
    Block, Bonus, Button, ButtonAction, ButtonStyle, Claim, CodeInfo, Event, EventKind, Field,
    FieldKind, ForeignCode, Form, Grant, GrantSource, Licence, NoticeKind, Principal, Product,
    Purchase, Request, Response, Surface, Table, TopUp, accounts, commerce, json, markdown, notice,
    page,
};
use gono_plugin_sdk::types::{AccountId, Method, Refusal};
use gono_plugin_sdk::{crypto, form, money, settings, store};
use serde::Deserialize;

#[derive(Default, Deserialize)]
struct Settings {
    /// Features by tier, for licence tokens.
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    /// The share of a top-up's credits added for free, in percent (0 to 100).
    #[serde(default)]
    bonus_percent: u8,
}

fn refusal(code: &str, message: &str) -> Refusal {
    Refusal {
        code: code.into(),
        message: message.into(),
    }
}

struct Example;

impl Product for Example {
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        if purchase.plan == "lifetime"
            && commerce::get_entitlement(purchase.account).is_some_and(|e| e.plan == "lifetime")
        {
            return Err(refusal(
                "already-lifetime",
                "This account has the lifetime plan already.",
            ));
        }
        Ok(())
    }

    fn adjust_grant(mut grant: Grant) -> Grant {
        if grant.source == GrantSource::Code && grant.note.is_none() {
            grant.note = Some("redeemed code".into());
        }
        grant
    }

    fn licence_claims(licence: Licence) -> Vec<Claim> {
        let settings: Settings = settings().unwrap_or_default();
        // The tier of the entitlement the token licenses: the account's own, or its
        // organization's through a seat.
        let Some(features) = settings.features.get(&licence.entitlement.tier) else {
            return Vec::new();
        };
        vec![Claim {
            name: "features".into(),
            value: serde_json::to_string(&features).unwrap_or_else(|_| "[]".into()),
        }]
    }

    fn redeem(code: CodeInfo, mut grant: Grant) -> Result<Grant, Refusal> {
        if code.note.contains("double") {
            grant.months *= 2;
        }
        Ok(grant)
    }

    fn redeem_foreign(code: ForeignCode) -> Result<Option<Grant>, Refusal> {
        let account = code.account;
        // P-<plan>-<serial>-<first 16 hex digits of HMAC-SHA256("<plan>-<serial>")>
        let Some(rest) = code.text.trim().strip_prefix("P-") else {
            return Ok(None);
        };
        let Some((signed, mac)) = rest.rsplit_once('-') else {
            return Ok(None);
        };
        let Some((plan, _serial)) = signed.rsplit_once('-') else {
            return Ok(None);
        };
        let expected =
            crypto::hmac_sha256(&crypto::Secret::Named("partner".into()), signed.as_bytes())
                .map_err(|_| refusal("unavailable", "Partner codes cannot be checked now."))?;
        if !hex_encode(&expected[..8]).eq_ignore_ascii_case(mac) {
            return Err(refusal("invalid-code", "This partner code is not valid."));
        }
        match store::add(
            &format!("partner:{signed}"),
            account.to_string().as_bytes(),
            None,
        ) {
            Ok(true) => {}
            Ok(false) => return Err(refusal("used-code", "This partner code was used already.")),
            Err(_) => {
                return Err(refusal(
                    "unavailable",
                    "Partner codes cannot be redeemed now.",
                ));
            }
        }
        gono_plugin_sdk::info!("partner code {signed} redeemed by account {account}");
        Ok(Some(Grant {
            account,
            plan: plan.into(),
            tier: String::new(),
            months: 1,
            days: 0,
            seats: 0,
            source: GrantSource::Plugin,
            reference: format!("partner:{signed}"),
            note: Some("partner code".into()),
            kind: None,
            quantity: 1,
            extra: String::new(),
        }))
    }

    fn on_event(event: Event) -> Result<(), String> {
        let EventKind::OrderPaid(_) = event.kind else {
            return Ok(());
        };
        // Delivery is at least once: remember the event, count it once.
        match store::add(
            &format!("event:{}", event.id),
            b"",
            Some(event.at + 30 * 86400),
        ) {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => return Err(format!("{error:?}")),
        }
        let key = format!("paid:{}", event.account);
        let count = store::get(&key)
            .map_err(|error| format!("{error:?}"))?
            .and_then(|value| String::from_utf8(value).ok()?.parse::<u64>().ok())
            .unwrap_or(0);
        store::put(&key, (count + 1).to_string().as_bytes(), None)
            .map_err(|error| format!("{error:?}"))
    }

    fn top_up_bonus(top_up: TopUp) -> Bonus {
        let settings: Settings = settings().unwrap_or_default();
        let percent = settings.bonus_percent.min(100);
        if percent == 0 {
            return Bonus {
                amount: 0,
                note: None,
                extra: String::new(),
            };
        }
        Bonus {
            amount: top_up.credits.amount * i64::from(percent) / 100,
            note: Some(format!("{percent}% bonus")),
            extra: String::new(),
        }
    }

    fn handle(request: Request) -> Response {
        match (
            request.surface,
            request.method,
            request.path.as_str(),
            request.principal,
        ) {
            (Surface::Web, Method::Get, "", Principal::Visitor(account)) => {
                home(account, &request.query)
            }
            (Surface::Web, Method::Post, "feedback", Principal::Visitor(account)) => {
                let fields = form::parse(&request.body);
                let text = form::get(&fields, "text").unwrap_or("").trim();
                if text.is_empty() || text.len() > 2000 {
                    return Response::Redirect("./?feedback=invalid".into());
                }
                match store::put(&format!("feedback:{account}"), text.as_bytes(), None) {
                    Ok(()) => Response::Redirect("./?feedback=saved".into()),
                    Err(_) => Response::Redirect("./?feedback=failed".into()),
                }
            }
            (Surface::Web, _, _, Principal::Nobody) => page(
                "Example",
                vec![notice(
                    NoticeKind::Info,
                    "Sign in to see your subscription.",
                )],
            ),
            (Surface::Api, Method::Get, "status", Principal::Device(device)) => {
                let entitlement = commerce::get_entitlement(device.account);
                let organization = accounts::get(device.account)
                    .and_then(|account| account.organization)
                    .map(|organization| organization.name);
                let storage = accounts::get_storage(device.account).map(|storage| {
                    serde_json::json!({
                        "used": storage.files + storage.uploads,
                        "quota": storage.quota,
                        "read_only": storage.read_only,
                    })
                });
                json(
                    200,
                    &serde_json::json!({
                        "plan": entitlement.as_ref().map(|e| e.plan.clone()),
                        "tier": entitlement.as_ref().map(|e| e.tier.clone()),
                        "paid_until": entitlement.as_ref().map(|e| e.paid_until),
                        "updates_until": entitlement.as_ref().and_then(|e| e.updates_until),
                        "licence_tier": entitlement.as_ref().and_then(|e| e.licence_tier.clone()),
                        "organization": organization,
                        "storage": storage,
                    }),
                )
            }
            _ => Response::NotFound,
        }
    }
}

fn home(account: AccountId, query: &str) -> Response {
    let name = accounts::get(account)
        .map(|a| a.display_name)
        .unwrap_or_default();
    let mut blocks = vec![markdown(format!(
        "# Hello, {name}\n\nThis page comes from a plugin."
    ))];
    match form::get(&form::parse(query.as_bytes()), "feedback") {
        Some("saved") => blocks.push(notice(NoticeKind::Success, "Thank you for your feedback.")),
        Some("invalid") => blocks.push(notice(
            NoticeKind::Error,
            "Write between 1 and 2000 characters.",
        )),
        Some(_) => blocks.push(notice(
            NoticeKind::Warning,
            "Your feedback could not be saved.",
        )),
        None => {}
    }
    let orders = commerce::orders(account);
    if !orders.is_empty() {
        blocks.push(Block::Table(Table {
            head: vec!["Order".into(), "Plan".into(), "Price".into()],
            rows: orders
                .iter()
                .map(|o| {
                    vec![
                        o.number.clone(),
                        o.plan.clone(),
                        format!("{} {}", money::format(o.price.amount), o.price.currency),
                    ]
                })
                .collect(),
        }));
    }
    let saved = store::get(&format!("feedback:{account}")).ok().flatten();
    blocks.push(Block::Form(Form {
        action: "feedback".into(),
        fields: vec![Field {
            name: "text".into(),
            label: "Feedback".into(),
            kind: FieldKind::Textarea,
            value: saved
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default(),
            required: true,
            error: None,
            help: Some("We read every message.".into()),
        }],
        submit: "Send".into(),
    }));
    blocks.push(Block::Button(Button {
        label: "Buy".into(),
        action: ButtonAction::Link("/purchase/example-app".into()),
        style: ButtonStyle::Primary,
    }));
    page("Example", blocks)
}

// Every hook: without a list, the server calls each one.
gono_plugin_sdk::export_product!(Example);
