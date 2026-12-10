//! Template T6 of Gono Cloud: **team seats** (团队席位). An app's seats for a team: an
//! organization's payer buys them and assigns them to its members, who get licences and services.
//! The engine does all of that from the configuration (`gono-cloud.toml` next to this crate), so
//! the plugin is optional. This sample follows the organization's members and seats through
//! their events (`member-joined`, `member-left`, `seat-assigned`, `seat-removed`), and may keep
//! the product for organizations, driven by `[products.<slug>.settings]` and off unless set:
//!
//! - **Organizations only** (`may-buy`): with `organizations_only`, a person's account cannot
//!   buy the product or start its trial; an organization's payer buys for the organization,
//!   whose purchases name it (`purchase.organization`).
//! - **The team in the token** (`licence-claims`): with `seat_claims`, the licence tokens of a
//!   member with a seat carry `organization` (the organization's id) and `organization_name`,
//!   so the app knows offline which team's shared data to open. The server tells the hook the
//!   organization whose entitlement a token licenses, so the plugin keeps nothing of its own.
//! - **A directory for the app's own server** (`on-event`): with `directory_url` (its host in
//!   `http_hosts`), each of the four events is posted there as JSON with the member's username
//!   and display name, so a team server can add and remove members and seats as they change.
//!   It is signed with HMAC-SHA256 under the key `directory` when the product has one
//!   (`X-Gono-Signature`, hex). A failure is retried by the server.
//!
//! Copy the directory, rename the crate, change what your product needs, then build it with
//! `cargo build --release --target wasm32-wasip2` and pin the component in the configuration
//! (`gono-cloud plugin check` prints its SHA-256). `docs/plugins.md` explains every hook.

use gono_plugin_sdk::encoding::hex_encode;
use gono_plugin_sdk::product::{
    Claim, Event, EventKind, Licence, MemberEvent, MemberReason, Product, Purchase, SeatEvent,
    SeatReason, accounts,
};
use gono_plugin_sdk::types::{Method, Organization, Refusal};
use gono_plugin_sdk::{crypto, http, settings};
use serde::Deserialize;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether only organizations may buy the product: a person's account is refused.
    pub organizations_only: bool,
    /// Whether the tokens of a member with a seat name its organization.
    pub seat_claims: bool,
    /// Where the members and seats are posted, if anywhere: an `https://` URL whose host is in
    /// `http_hosts`.
    pub directory_url: Option<String>,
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

/// The refusal of a purchase by a person's account, in its language.
pub fn organizations_only(zh: bool) -> Refusal {
    let message = if zh {
        "这个产品只卖给组织：请由组织的付款人为组织购买。"
    } else {
        "This product is sold to organizations only: an organization's payer buys it for the \
         organization."
    };
    Refusal {
        code: "organizations-only".into(),
        message: message.into(),
    }
}

/// The claims of a member with a seat of `organization`.
pub fn seat_claims(organization: &Organization) -> Vec<Claim> {
    vec![
        Claim {
            name: "organization".into(),
            value: organization.id.to_string(),
        },
        Claim {
            name: "organization_name".into(),
            value: serde_json::Value::from(organization.name.as_str()).to_string(),
        },
    ]
}

fn member_reason(reason: &MemberReason) -> &str {
    match reason {
        MemberReason::Invited => "invited",
        MemberReason::Payer => "payer",
        MemberReason::Left => "left",
        MemberReason::Removed => "removed",
        MemberReason::Dissolved => "dissolved",
        // A reason of a later server, by its name.
        MemberReason::Other(other) => &other.name,
    }
}

fn seat_reason(reason: &SeatReason) -> &str {
    match reason {
        SeatReason::Assigned => "assigned",
        SeatReason::Renewed => "renewed",
        SeatReason::TakenBack => "taken_back",
        SeatReason::Left => "left",
        SeatReason::Removed => "removed",
        SeatReason::Reduced => "reduced",
        SeatReason::Lapsed => "lapsed",
        SeatReason::Dissolved => "dissolved",
        SeatReason::Other(other) => &other.name,
    }
}

/// What the directory gets of an organization event, with the member as `accounts.get` names
/// it (`None` once it is gone); `None` for any other event.
pub fn directory_json(
    event: &Event,
    member: Option<&accounts::Account>,
) -> Option<serde_json::Value> {
    let organization = |id: i64, name: &str| serde_json::json!({ "id": id, "name": name });
    let (kind, facts) = match &event.kind {
        EventKind::MemberJoined(MemberEvent {
            organization: id,
            name,
            reason,
        }) => (
            "member.joined",
            serde_json::json!({
                "organization": organization(*id, name),
                "reason": member_reason(reason),
            }),
        ),
        EventKind::MemberLeft(MemberEvent {
            organization: id,
            name,
            reason,
        }) => (
            "member.left",
            serde_json::json!({
                "organization": organization(*id, name),
                "reason": member_reason(reason),
            }),
        ),
        EventKind::SeatAssigned(seat) => ("seat.assigned", seat_facts(seat, organization)),
        EventKind::SeatRemoved(seat) => ("seat.removed", seat_facts(seat, organization)),
        _ => return None,
    };
    let mut body = facts;
    body["id"] = event.id.into();
    body["at"] = event.at.into();
    body["kind"] = kind.into();
    body["account"] = serde_json::json!({
        "id": event.account,
        "username": member.map(|account| account.username.as_str()),
        "display_name": member.map(|account| account.display_name.as_str()),
    });
    Some(body)
}

fn seat_facts(
    seat: &SeatEvent,
    organization: impl Fn(i64, &str) -> serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "organization": organization(seat.organization, &seat.name),
        "tier": seat.tier,
        "reason": seat_reason(&seat.reason),
    })
}

/// Posts the directory's JSON of `event` to `url`, signed when the product has the key
/// `directory`.
fn post(url: String, event: &Event) -> Result<(), String> {
    let member = accounts::get(event.account);
    let Some(body) = directory_json(event, member.as_ref()) else {
        return Ok(());
    };
    let body = body.to_string().into_bytes();
    let mut headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("x-gono-event".to_owned(), event.id.to_string()),
    ];
    if let Ok(mac) = crypto::hmac_sha256(&crypto::Secret::Named("directory".into()), &body) {
        headers.push(("x-gono-signature".to_owned(), hex_encode(&mac)));
    }
    let response = http::send(&http::Request {
        method: Method::Post,
        url,
        headers,
        body,
        extra: String::new(),
    })
    .map_err(|error| format!("the directory failed: {error:?}"))?;
    if (200..300).contains(&response.status) {
        Ok(())
    } else {
        Err(format!("the directory answered {}", response.status))
    }
}

struct TeamSeats;

impl Product for TeamSeats {
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        if purchase.organization.is_some() || !load().organizations_only {
            return Ok(());
        }
        let zh = accounts::get(purchase.account).is_some_and(|account| account.language == "zh");
        Err(organizations_only(zh))
    }

    fn on_event(event: Event) -> Result<(), String> {
        match load().directory_url {
            Some(url) => post(url, &event),
            None => Ok(()),
        }
    }

    fn licence_claims(licence: Licence) -> Vec<Claim> {
        // Only a token of the organization's entitlement, held through a seat, names it.
        match licence.organization {
            Some(organization) if load().seat_claims => seat_claims(&organization),
            _ => Vec::new(),
        }
    }
}

// The hooks it overrides: the server calls only these, and queues the product's events because
// `on_event` is one of them.
gono_plugin_sdk::export_product!(TeamSeats, hooks: [may_buy, licence_claims, on_event]);

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: EventKind) -> Event {
        Event {
            id: 61,
            account: 3,
            at: 1_800_000_000,
            kind,
            extra: String::new(),
        }
    }

    #[test]
    fn claims_name_the_organization() {
        let claims = seat_claims(&Organization {
            id: 7,
            name: "Acme \"East\"".into(),
        });
        let claims: Vec<(&str, &str)> = claims
            .iter()
            .map(|claim| (claim.name.as_str(), claim.value.as_str()))
            .collect();
        assert_eq!(
            claims,
            [
                ("organization", "7"),
                ("organization_name", r#""Acme \"East\"""#)
            ]
        );
    }

    #[test]
    fn the_directory_gets_members_and_seats() {
        let carol = accounts::Account {
            id: 3,
            username: "carol".into(),
            display_name: "Carol".into(),
            created: 0,
            has_email: true,
            language: "en".into(),
            organization: None,
            extra: String::new(),
        };
        let seat = event(EventKind::SeatRemoved(SeatEvent {
            organization: 7,
            name: "Acme".into(),
            product: "my-team".into(),
            tier: "team".into(),
            reason: SeatReason::TakenBack,
        }));
        assert_eq!(
            directory_json(&seat, Some(&carol)).unwrap(),
            serde_json::json!({
                "id": 61,
                "at": 1_800_000_000,
                "kind": "seat.removed",
                "organization": {"id": 7, "name": "Acme"},
                "tier": "team",
                "reason": "taken_back",
                "account": {"id": 3, "username": "carol", "display_name": "Carol"},
            })
        );
        let joined = event(EventKind::MemberJoined(MemberEvent {
            organization: 7,
            name: "Acme".into(),
            reason: MemberReason::Invited,
        }));
        let body = directory_json(&joined, None).unwrap();
        assert_eq!(body["kind"], "member.joined");
        assert_eq!(body["reason"], "invited");
        assert_eq!(body["account"]["username"], serde_json::Value::Null);
        assert!(directory_json(&event(EventKind::AccountDeleted), None).is_none());
    }

    #[test]
    fn persons_are_told_who_buys() {
        assert_eq!(organizations_only(false).code, "organizations-only");
        assert!(organizations_only(true).message.contains("组织的付款人"));
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"claims": true})).is_err());
    }
}
