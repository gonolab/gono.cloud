//! What a product's plugin decides in the commerce engine (D5): the hooks of the WIT world
//! `product` (`wit/product.wit`), seen from the engine.
//!
//! The engine calls [`Hooks`], which the server implements over its plugins
//! (`gono-server-plugins`) and installs in the [`Products`] registry
//! ([`Products::set_hooks`]); tests install fakes. Without them ([`NoHooks`]) every hook
//! answers its default: buying is allowed, grants are what the plan gives, tokens carry the
//! engine's fields only, codes grant their plan, and other text is no code.
//!
//! - **Outside transactions.** A plugin may call back into the server (its `store`, the
//!   `commerce` import), which writes: so the engine asks its hooks before it opens the write
//!   transaction of a change, never inside one ([`crate::db::begin_immediate`] would wait for
//!   itself).
//! - **Failures.** A hook that fails (a trap, a timeout, too many calls at once) fails the
//!   operation that asked it ([`Error::Plugin`]): a payment report is then answered with an
//!   error and reported again by its channel, a grant or a token is refused for now.
//! - **What a plugin may change.** `adjust-grant` and `redeem` may change a grant's months,
//!   days, seats and note; the plan, the tier, the account, the source and the reference stay
//!   the engine's ([`Adjust`]).

use std::{fmt, sync::Arc};

use async_trait::async_trait;

use crate::{
    db::Pool,
    entitlements::{self, Source},
    error::{Error, Result},
    products::{Length, MAX_PLAN_DAYS, MAX_PLAN_MONTHS, Plan, Product, Products},
};

/// The longest note a plugin may keep with a grant, in characters.
pub const MAX_NOTE_CHARS: usize = 200;

/// The client a user is on, as far as the server can tell (`client` of `wit/types.wit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// A browser on a computer.
    Browser,
    /// A browser on a phone or tablet, outside WeChat.
    MobileBrowser,
    /// WeChat's built-in browser.
    WechatBrowser,
    /// The WeChat mini program.
    MiniProgram,
    /// An app of the product (a device signed in to the account API).
    App,
}

impl Client {
    /// The client of a browser that sent `user_agent`.
    pub fn of_browser(user_agent: &str) -> Self {
        let lower = user_agent.to_ascii_lowercase();
        if lower.contains("micromessenger") {
            Self::WechatBrowser
        } else if ["mobile", "android", "iphone", "ipad"]
            .iter()
            .any(|word| lower.contains(word))
        {
            Self::MobileBrowser
        } else {
            Self::Browser
        }
    }
}

/// Why a plugin refuses what a user asked for: a code for programs (`minor-limit`), a message
/// for people, shown as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Lower-case letters, digits and `-`.
    pub code: String,
    /// In the language of the request.
    pub message: String,
}

/// An organization, as plugins see it (`organization` of `wit/types.wit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Organization {
    /// Its ID.
    pub id: i64,
    /// Its name.
    pub name: String,
}

/// The organization account `user_id` is the holder of ([`crate::organizations`]), if it is one.
pub async fn holder_of(pool: &Pool, user_id: i64) -> Result<Option<Organization>> {
    Ok(crate::organizations::of_holder(pool, user_id)
        .await?
        .map(|organization| Organization {
            id: organization.id,
            name: organization.name,
        }))
}

/// What an account is about to buy (`may-buy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Purchase {
    /// The account.
    pub user_id: i64,
    /// The plan.
    pub plan: String,
    /// The plan's tier.
    pub tier: String,
    /// The payment channel the buyer chose (`[payments.<id>]`); empty for a free trial.
    pub channel: String,
    /// What the order will cost, in minor units of `currency`; 0 for a free trial.
    pub amount: i64,
    /// The currency; empty for a free trial.
    pub currency: String,
    /// Where the buyer is.
    pub client: Client,
    /// The organization the account is the holder of, when an organization buys.
    pub organization: Option<Organization>,
}

/// A paid top-up of prepaid credits about to be credited (`top-up-bonus`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopUp {
    /// The account.
    pub user_id: i64,
    /// The credits plan.
    pub plan: String,
    /// The paid order.
    pub order_id: i64,
    /// The credits it buys (the plan's list price), in minor units of `currency`.
    pub credits: i64,
    /// What the buyer paid, in minor units of `currency`.
    pub paid: i64,
    /// The order's currency.
    pub currency: String,
}

/// Credits a plugin adds to a top-up for free (`top-up-bonus`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bonus {
    /// In minor units of the top-up's currency.
    pub amount: i64,
    /// Kept with the top-up in the ledger.
    pub note: Option<String>,
}

/// A grant the engine is about to make, as a plugin sees it (`grant` of `wit/product.wit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    /// The account.
    pub user_id: i64,
    /// The plan granted.
    pub plan: String,
    /// The plan's tier.
    pub tier: String,
    /// Calendar months granted.
    pub months: u32,
    /// Days granted, after the months.
    pub days: u32,
    /// The base seats the entitlement has afterwards (add-on seats not counted).
    pub seats: i64,
    /// Where the grant comes from.
    pub source: Source,
    /// The order, the code's batch, the admin's name, the plugin's reference.
    pub reference: String,
    /// A note kept with the grant in the audit log.
    pub note: Option<String>,
}

/// An activation code of the engine that an account redeems (`code-info`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeInfo {
    /// The batch's id.
    pub batch: i64,
    /// The plan the code grants.
    pub plan: String,
    /// The batch's name.
    pub note: String,
}

/// A device that asks for a licence (`licence-claims`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The device's id.
    pub id: i64,
    /// Its name.
    pub name: String,
    /// Its platform (`windows`, `macos`, ...).
    pub platform: String,
}

/// A field a plugin adds to licence tokens: its name and its value (JSON text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The name.
    pub name: String,
    /// The value, JSON text.
    pub value: String,
}

/// The hooks a product's plugin exports; the engine skips the work of the others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Exports {
    /// `may-buy`.
    pub may_buy: bool,
    /// `adjust-grant`.
    pub adjust_grant: bool,
    /// `licence-claims`.
    pub licence_claims: bool,
    /// `redeem`.
    pub redeem: bool,
    /// `redeem-foreign`.
    pub redeem_foreign: bool,
    /// `on-event`.
    pub on_event: bool,
    /// `handle`.
    pub handle: bool,
    /// `top-up-bonus`.
    pub top_up_bonus: bool,
}

/// The product plugins' hooks, by product slug. An `Err` is a failed call (the message names
/// the plugin's failure); the engine turns it into [`Error::Plugin`].
#[async_trait]
pub trait Hooks: Send + Sync {
    /// The hooks the plugin of `product` exports; none without a plugin.
    fn exports(&self, product: &str) -> Exports;

    /// `may-buy`: whether the account may buy what `purchase` says.
    async fn may_buy(
        &self,
        product: &str,
        purchase: &Purchase,
    ) -> std::result::Result<std::result::Result<(), Refusal>, String>;

    /// `adjust-grant`: the grant as the plugin wants it.
    async fn adjust_grant(
        &self,
        product: &str,
        draft: &Draft,
    ) -> std::result::Result<Draft, String>;

    /// `redeem`: what a valid code of the engine grants, or why it does not.
    async fn redeem(
        &self,
        product: &str,
        code: &CodeInfo,
        draft: &Draft,
    ) -> std::result::Result<std::result::Result<Draft, Refusal>, String>;

    /// `redeem-foreign`: what `text`, which is no code of the engine, grants: `None` when it is
    /// not the plugin's either.
    async fn redeem_foreign(
        &self,
        product: &str,
        text: &str,
        user_id: i64,
    ) -> std::result::Result<std::result::Result<Option<Draft>, Refusal>, String>;

    /// `licence-claims`: what tokens of `device` carry besides the engine's fields.
    async fn licence_claims(
        &self,
        product: &str,
        user_id: i64,
        device: &Device,
    ) -> std::result::Result<Vec<Claim>, String>;

    /// `top-up-bonus`: credits to add to a top-up for free. None by default.
    async fn top_up_bonus(
        &self,
        product: &str,
        top_up: &TopUp,
    ) -> std::result::Result<Bonus, String> {
        let _ = (product, top_up);
        Ok(Bonus::default())
    }
}

/// No plugins: every hook answers its default without being asked.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

#[async_trait]
impl Hooks for NoHooks {
    fn exports(&self, _: &str) -> Exports {
        Exports::default()
    }

    async fn may_buy(
        &self,
        _: &str,
        _: &Purchase,
    ) -> std::result::Result<std::result::Result<(), Refusal>, String> {
        Ok(Ok(()))
    }

    async fn adjust_grant(&self, _: &str, draft: &Draft) -> std::result::Result<Draft, String> {
        Ok(draft.clone())
    }

    async fn redeem(
        &self,
        _: &str,
        _: &CodeInfo,
        draft: &Draft,
    ) -> std::result::Result<std::result::Result<Draft, Refusal>, String> {
        Ok(Ok(draft.clone()))
    }

    async fn redeem_foreign(
        &self,
        _: &str,
        _: &str,
        _: i64,
    ) -> std::result::Result<std::result::Result<Option<Draft>, Refusal>, String> {
        Ok(Ok(None))
    }

    async fn licence_claims(
        &self,
        _: &str,
        _: i64,
        _: &Device,
    ) -> std::result::Result<Vec<Claim>, String> {
        Ok(Vec::new())
    }
}

/// The hooks a [`Products`] registry holds: [`NoHooks`] until the server installs its own.
/// Registries compare equal whatever hooks they hold.
#[derive(Clone)]
pub struct HookSlot(pub Arc<dyn Hooks>);

impl Default for HookSlot {
    fn default() -> Self {
        Self(Arc::new(NoHooks))
    }
}

impl fmt::Debug for HookSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HookSlot")
    }
}

impl PartialEq for HookSlot {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for HookSlot {}

/// What the engine takes of a grant a plugin adjusted: its length, and its seats and note if
/// the plugin set them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adjust {
    /// Calendar months granted.
    pub months: u32,
    /// Days granted after the months.
    pub days: u32,
    /// The base seats the entitlement has afterwards, if the plugin changed them.
    pub seats: Option<i64>,
    /// A note for the audit log.
    pub note: Option<String>,
}

impl Adjust {
    /// The end of a grant of this length that starts at `start`.
    pub fn end(&self, start: i64) -> i64 {
        entitlements::add_months(start, self.months).saturating_add(i64::from(self.days) * 86_400)
    }
}

/// The months and days a grant of `plan` gives ([`Plan::length`]): a perpetual plan's update
/// period.
pub fn plan_length(plan: &Plan) -> (u32, u32) {
    match plan.length() {
        Length::Months(months) => (months, 0),
        Length::Days(days) => (0, days),
    }
}

/// The grant of `plan` of `product` to `user_id` that the engine would make, before plugins: the
/// plan's length, and the seats the entitlement would have (its own while its tier stays, the
/// tier's otherwise).
#[allow(clippy::too_many_arguments)]
pub async fn draft(
    pool: &Pool,
    products: &Products,
    product: &Product,
    plan: &Plan,
    user_id: i64,
    source: Source,
    reference: &str,
    now: i64,
) -> Result<Draft> {
    let current = entitlements::get(pool, products, user_id, &product.slug, now).await?;
    let seats = match current {
        Some(entitlement) if entitlement.tier == plan.tier => entitlement.base_seats,
        _ => product.seats_of(&plan.tier),
    };
    let (months, days) = plan_length(plan);
    Ok(Draft {
        user_id,
        plan: plan.id.clone(),
        tier: plan.tier.clone(),
        months,
        days,
        seats,
        source,
        reference: reference.to_owned(),
        note: None,
    })
}

/// A plugin's note as the engine keeps it: at most [`MAX_NOTE_CHARS`] characters without
/// control characters, `None` when blank.
fn clean_note(note: Option<&str>) -> Option<String> {
    note.map(|note| {
        note.chars()
            .filter(|c| !c.is_control())
            .take(MAX_NOTE_CHARS)
            .collect::<String>()
    })
    .filter(|note| !note.trim().is_empty())
}

/// What the engine takes of `adjusted`, which a plugin made of `proposed`: months and days
/// unless both are 0 (then the plan's) or either is longer than a plan may be (then capped),
/// seats if they changed and are 1 to [`entitlements::MAX_SEATS`], and a note of at most
/// [`MAX_NOTE_CHARS`] characters without control characters. Everything else stays the
/// engine's.
pub fn accept(proposed: &Draft, adjusted: &Draft) -> Adjust {
    let (months, days) = if adjusted.months == 0 && adjusted.days == 0 {
        (proposed.months, proposed.days)
    } else {
        (
            adjusted.months.min(MAX_PLAN_MONTHS),
            adjusted.days.min(MAX_PLAN_DAYS),
        )
    };
    let seats = (adjusted.seats != proposed.seats
        && (1..=entitlements::MAX_SEATS).contains(&adjusted.seats))
    .then_some(adjusted.seats);
    let note = clean_note(adjusted.note.as_deref());
    Adjust {
        months,
        days,
        seats,
        note,
    }
}

/// Asks the plugin of `draft`'s product to adjust it (`adjust-grant`), if it exports the hook:
/// what the engine takes of the answer ([`accept`]), or `None` when there is nothing to ask.
pub async fn adjust(products: &Products, product: &str, draft: &Draft) -> Result<Option<Adjust>> {
    let hooks = products.hooks();
    if !hooks.exports(product).adjust_grant {
        return Ok(None);
    }
    let adjusted = hooks
        .adjust_grant(product, draft)
        .await
        .map_err(|message| plugin_error(product, "adjust-grant", message))?;
    Ok(Some(accept(draft, &adjusted)))
}

/// What the engine takes of a plugin's `bonus` for `top_up`: at least 0, at most the credits
/// bought, and a note of at most [`MAX_NOTE_CHARS`] characters without control characters.
pub fn accept_bonus(top_up: &TopUp, bonus: &Bonus) -> Bonus {
    let note = clean_note(bonus.note.as_deref());
    Bonus {
        amount: bonus.amount.clamp(0, top_up.credits.max(0)),
        note,
    }
}

/// Asks the plugin of `product` (if it exports `top-up-bonus`) for credits to add to
/// `top_up`: what the engine takes of the answer ([`accept_bonus`]), or `None` when there is
/// nothing to ask.
pub async fn top_up_bonus(
    products: &Products,
    product: &str,
    top_up: &TopUp,
) -> Result<Option<Bonus>> {
    let hooks = products.hooks();
    if !hooks.exports(product).top_up_bonus {
        return Ok(None);
    }
    let bonus = hooks
        .top_up_bonus(product, top_up)
        .await
        .map_err(|message| plugin_error(product, "top-up-bonus", message))?;
    Ok(Some(accept_bonus(top_up, &bonus)))
}

/// Asks the plugin of `product` (if it exports `may-buy`) whether the account may buy what
/// `purchase` says.
pub async fn may_buy(
    products: &Products,
    product: &str,
    purchase: &Purchase,
) -> Result<std::result::Result<(), Refusal>> {
    let hooks = products.hooks();
    if !hooks.exports(product).may_buy {
        return Ok(Ok(()));
    }
    hooks
        .may_buy(product, purchase)
        .await
        .map_err(|message| plugin_error(product, "may-buy", message))
}

/// The error of a failed hook.
pub fn plugin_error(product: &str, hook: &str, message: String) -> Error {
    Error::Plugin(format!(
        "the plugin of {product} failed in {hook}: {message}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Draft {
        Draft {
            user_id: 1,
            plan: "month".into(),
            tier: "default".into(),
            months: 1,
            days: 0,
            seats: 5,
            source: Source::Order,
            reference: "7".into(),
            note: None,
        }
    }

    #[test]
    fn plugins_change_length_seats_and_note_only() {
        let proposed = draft();
        let unchanged = accept(&proposed, &proposed);
        assert_eq!(
            unchanged,
            Adjust {
                months: 1,
                days: 0,
                seats: None,
                note: None
            }
        );
        let adjusted = Draft {
            user_id: 2,
            plan: "year".into(),
            tier: "pro".into(),
            months: 1,
            days: 7,
            seats: 8,
            source: Source::Admin,
            reference: "other".into(),
            note: Some(format!("bonus\u{7}{}", "x".repeat(300))),
        };
        let taken = accept(&proposed, &adjusted);
        assert_eq!((taken.months, taken.days, taken.seats), (1, 7, Some(8)));
        let note = taken.note.unwrap();
        assert!(note.starts_with("bonusx") && note.chars().count() == MAX_NOTE_CHARS);

        // No time at all keeps the plan's; too long is capped; seats out of range are ignored.
        let none = accept(
            &proposed,
            &Draft {
                months: 0,
                days: 0,
                seats: 0,
                ..draft()
            },
        );
        assert_eq!((none.months, none.days, none.seats), (1, 0, None));
        let long = accept(
            &proposed,
            &Draft {
                months: 1000,
                days: 100_000,
                seats: 51,
                ..draft()
            },
        );
        assert_eq!(
            (long.months, long.days, long.seats),
            (MAX_PLAN_MONTHS, MAX_PLAN_DAYS, None)
        );
        assert_eq!(
            Adjust {
                months: 1,
                days: 2,
                seats: None,
                note: None
            }
            .end(0),
            entitlements::add_months(0, 1) + 2 * 86_400
        );
    }

    #[test]
    fn clients_are_told_by_their_user_agent() {
        assert_eq!(
            Client::of_browser("Mozilla/5.0 (Windows NT 10.0) Firefox/130.0"),
            Client::Browser
        );
        assert_eq!(
            Client::of_browser("Mozilla/5.0 (iPhone; CPU iPhone OS 17_0) Mobile/15E148"),
            Client::MobileBrowser
        );
        assert_eq!(
            Client::of_browser("Mozilla/5.0 (Linux; Android 14) MicroMessenger/8.0.50"),
            Client::WechatBrowser
        );
    }
}
