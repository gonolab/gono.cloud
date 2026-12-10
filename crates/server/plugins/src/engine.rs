//! The engine and the product plugins, both ways: the hooks the commerce engine calls
//! ([`gono_server_core::hooks::Hooks`]) answered by the loaded plugins ([`PluginHooks`]), and
//! the `accounts` and `commerce` imports answered by the engine ([`EngineAccounts`],
//! [`EngineCommerce`]).
//!
//! The server builds them in this order: an empty [`Plugins`], the hooks over it installed in
//! the product registry, the registry shared, the host with these services, and then the
//! plugins loaded into the [`Plugins`] the hooks already hold. Once the server's payment engine
//! exists, it installs itself in the host's [`Refunds`], so that a plugin's `revoke` tells the
//! account what an admin's refund would.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use gono_server_core::{
    audit::Actor,
    db::{self, Pool},
    entitlements::{self, NewGrant, Source},
    events as outbox, hooks, orders,
    products::Products,
    quota::{self, Quotas},
    refunds::{self, Effect, NewRefund},
    users::{self, CreatedVia},
};

use crate::{
    Plugins,
    events::{self, EntitlementEnd, EventKind, RefundEffect, RefundOrigin},
    product_types::{
        Bonus, Claim, CodeInfo, Device, ForeignCode, Grant, GrantSource, Licence, Purchase, TopUp,
    },
    services::{
        Account, Accounts, Commerce, CommerceError, Entitlement, Grace, GraceReason, Order,
        OrderStatus, QuotaSource, Storage,
    },
    types::{AccountId, Client, Extension, Money, OrderKind, Organization, Refusal},
};

/// The longest reference a plugin keeps with its grant (`commerce.grant`), in bytes.
pub const MAX_REFERENCE_BYTES: usize = 64;

/// The product plugins' hooks, as the engine calls them: the plugin of each product, as loaded
/// now (a reload replaces them under the same [`Plugins`]).
pub struct PluginHooks(pub Arc<Plugins>);

impl PluginHooks {
    fn plugin(&self, product: &str) -> Option<Arc<dyn crate::Product>> {
        self.0.product(product)
    }
}

fn exports_of(hooks: crate::Hooks) -> hooks::Exports {
    hooks::Exports {
        may_buy: hooks.may_buy,
        adjust_grant: hooks.adjust_grant,
        licence_claims: hooks.licence_claims,
        redeem: hooks.redeem,
        redeem_foreign: hooks.redeem_foreign,
        on_event: hooks.on_event,
        handle: hooks.handle,
        top_up_bonus: hooks.top_up_bonus,
    }
}

/// The plugin's order kind of the engine's.
pub fn order_kind(kind: hooks::OrderKind) -> OrderKind {
    match kind {
        hooks::OrderKind::Plan => OrderKind::Plan,
        hooks::OrderKind::Upgrade => OrderKind::Upgrade,
        hooks::OrderKind::Seats => OrderKind::Seats,
        hooks::OrderKind::Codes => OrderKind::Codes,
        hooks::OrderKind::Credits => OrderKind::Credits,
        hooks::OrderKind::Bill => OrderKind::Bill,
    }
}

/// The plugin's client of the engine's.
pub fn client(client: hooks::Client) -> Client {
    match client {
        hooks::Client::Browser => Client::Browser,
        hooks::Client::MobileBrowser => Client::MobileBrowser,
        hooks::Client::WechatBrowser => Client::WechatBrowser,
        hooks::Client::WechatMiniProgram => Client::WechatMiniProgram,
        hooks::Client::App => Client::App,
    }
}

fn grant_source(source: Source) -> GrantSource {
    grant_source_named(source.as_str())
}

/// The source of a grant as stored (`admin`, `order`, ...). A store's purchase is an order of
/// its channel, which `store` (never stored) would name as well.
fn grant_source_named(name: &str) -> GrantSource {
    match name {
        "admin" => GrantSource::Admin,
        "code" => GrantSource::Code,
        "order" | "store" => GrantSource::Order,
        "trial" => GrantSource::Trial,
        "plugin" => GrantSource::Plugin,
        other => GrantSource::Other(Extension::named(other)),
    }
}

fn seats_u32(seats: i64) -> u32 {
    u32::try_from(seats.max(0)).unwrap_or(u32::MAX)
}

fn grant_of(draft: &hooks::Draft) -> Grant {
    Grant {
        account: draft.user_id,
        plan: draft.plan.clone(),
        tier: draft.tier.clone(),
        months: draft.months,
        days: draft.days,
        seats: seats_u32(draft.seats),
        source: grant_source(draft.source),
        kind: draft.kind.map(order_kind),
        quantity: seats_u32(draft.quantity),
        reference: draft.reference.clone(),
        note: draft.note.clone(),
        extra: String::new(),
    }
}

/// The plugin's answer as a draft: what it may change (months, days, seats, note) from
/// `grant`, the rest from `draft` ([`hooks::accept`] checks the changes).
fn draft_of(draft: &hooks::Draft, grant: Grant) -> hooks::Draft {
    hooks::Draft {
        months: grant.months,
        days: grant.days,
        seats: i64::from(grant.seats),
        note: grant.note,
        ..draft.clone()
    }
}

fn organization(organization: &hooks::Organization) -> Organization {
    Organization {
        id: organization.id,
        name: organization.name.clone(),
    }
}

fn refusal(refusal: Refusal) -> hooks::Refusal {
    hooks::Refusal {
        code: refusal.code,
        message: refusal.message,
    }
}

#[async_trait]
impl hooks::Hooks for PluginHooks {
    fn exports(&self, product: &str) -> hooks::Exports {
        self.plugin(product)
            .map_or_else(hooks::Exports::default, |plugin| exports_of(plugin.hooks()))
    }

    async fn may_buy(
        &self,
        product: &str,
        purchase: &hooks::Purchase,
    ) -> Result<Result<(), hooks::Refusal>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Ok(()));
        };
        let asked = Purchase {
            account: purchase.user_id,
            kind: order_kind(purchase.kind),
            plan: purchase.plan.clone(),
            tier: purchase.tier.clone(),
            quantity: seats_u32(purchase.quantity),
            channel: purchase.channel.clone(),
            price: Money {
                amount: purchase.amount,
                currency: purchase.currency.clone(),
            },
            client: client(purchase.client),
            organization: purchase.organization.as_ref().map(organization),
            acting: purchase.acting,
            auto_renew: purchase.auto_renew,
            coupon: purchase.coupon.clone(),
            language: purchase.language.clone(),
            extra: String::new(),
        };
        match plugin.may_buy(&asked).await {
            Ok(answer) => Ok(answer.map_err(refusal)),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn adjust_grant(
        &self,
        product: &str,
        draft: &hooks::Draft,
    ) -> Result<hooks::Draft, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(draft.clone());
        };
        match plugin.adjust_grant(&grant_of(draft)).await {
            Ok(grant) => Ok(draft_of(draft, grant)),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn redeem(
        &self,
        product: &str,
        code: &hooks::CodeInfo,
        draft: &hooks::Draft,
    ) -> Result<Result<hooks::Draft, hooks::Refusal>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Ok(draft.clone()));
        };
        let info = CodeInfo {
            batch: code.batch,
            plan: code.plan.clone(),
            note: code.note.clone(),
            language: code.language.clone(),
            extra: String::new(),
        };
        match plugin.redeem(&info, &grant_of(draft)).await {
            Ok(answer) => Ok(answer.map(|grant| draft_of(draft, grant)).map_err(refusal)),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn redeem_foreign(
        &self,
        product: &str,
        text: &str,
        user_id: i64,
        language: &str,
    ) -> Result<Result<Option<hooks::Draft>, hooks::Refusal>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Ok(None));
        };
        let code = ForeignCode {
            text: text.to_owned(),
            account: user_id,
            language: language.to_owned(),
            extra: String::new(),
        };
        match plugin.redeem_foreign(&code).await {
            Ok(Ok(Some(grant))) => Ok(Ok(Some(hooks::Draft {
                user_id,
                plan: grant.plan,
                tier: grant.tier,
                months: grant.months,
                days: grant.days,
                seats: i64::from(grant.seats),
                source: Source::Plugin,
                kind: None,
                quantity: 1,
                reference: grant.reference,
                note: grant.note,
            }))),
            Ok(Ok(None)) => Ok(Ok(None)),
            Ok(Err(answer)) => Ok(Err(refusal(answer))),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn top_up_bonus(
        &self,
        product: &str,
        top_up: &hooks::TopUp,
    ) -> Result<hooks::Bonus, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(hooks::Bonus::default());
        };
        let money = |amount| Money {
            amount,
            currency: top_up.currency.clone(),
        };
        let asked = TopUp {
            account: top_up.user_id,
            plan: top_up.plan.clone(),
            order: top_up.order_id,
            credits: money(top_up.credits),
            paid: money(top_up.paid),
            extra: String::new(),
        };
        match plugin.top_up_bonus(&asked).await {
            Ok(Bonus { amount, note, .. }) => Ok(hooks::Bonus { amount, note }),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn licence_claims(
        &self,
        product: &str,
        licence: &hooks::Licence,
    ) -> Result<Vec<hooks::Claim>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Vec::new());
        };
        let asked = Licence {
            account: licence.user_id,
            device: Device {
                id: licence.device.id,
                name: licence.device.name.clone(),
                platform: licence.device.platform.clone(),
            },
            entitlement: entitlement(&licence.entitlement),
            organization: licence.organization.as_ref().map(organization),
            extra: String::new(),
        };
        match plugin.licence_claims(&asked).await {
            Ok(claims) => Ok(claims
                .into_iter()
                .map(|Claim { name, value }| hooks::Claim { name, value })
                .collect()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// The event a queued one is for its plugin. One this server cannot read (written by a later
/// server) is `other`, with its kind and facts as stored; a reason the WIT has no case for is
/// the reason's `other`.
pub fn event_of(queued: &outbox::Queued) -> events::Event {
    let kind = known_event(queued).unwrap_or_else(|| {
        EventKind::Other(Extension {
            name: queued.kind.clone(),
            data: queued.payload.clone(),
        })
    });
    events::Event {
        id: queued.id,
        account: queued.user_id,
        at: queued.at,
        kind,
        extra: String::new(),
    }
}

/// The case of the WIT a queued event has, if any.
fn known_event(queued: &outbox::Queued) -> Option<EventKind> {
    Some(match queued.event.clone()? {
        outbox::Event::OrderPaid {
            order,
            number,
            order_kind,
            plan,
            quantity,
            amount,
            currency,
            channel,
        } => EventKind::OrderPaid(events::OrderPaid {
            order,
            number,
            kind: OrderKind::named(&order_kind),
            plan,
            quantity: seats_u32(quantity),
            price: Money { amount, currency },
            channel,
        }),
        outbox::Event::OrderRefunded {
            order,
            number,
            amount,
            currency,
            full,
            refund_id,
            effect,
            origin,
        } => EventKind::OrderRefunded(events::OrderRefunded {
            order,
            number,
            refund: Money { amount, currency },
            full,
            refund_id,
            effect: match effect.as_str() {
                "full" => RefundEffect::Full,
                "shrink" => RefundEffect::Shrink,
                "keep" => RefundEffect::Keep,
                other => RefundEffect::Other(Extension::named(other)),
            },
            origin: match origin.as_str() {
                "admin" => RefundOrigin::Admin,
                "channel" => RefundOrigin::Channel,
                "store" => RefundOrigin::Store,
                "dispute" => RefundOrigin::Dispute,
                "plugin" => RefundOrigin::Plugin,
                other => RefundOrigin::Other(Extension::named(other)),
            },
        }),
        outbox::Event::EntitlementGranted {
            plan,
            tier,
            source,
            reference,
            paid_until,
            seats,
        } => EventKind::EntitlementGranted(events::EntitlementGranted {
            plan,
            tier,
            source: grant_source_named(&source),
            reference,
            paid_until,
            seats: seats_u32(seats),
        }),
        outbox::Event::EntitlementEnding { paid_until } => {
            EventKind::EntitlementEnding(EntitlementEnd { paid_until })
        }
        outbox::Event::EntitlementLapsed { paid_until } => {
            EventKind::EntitlementLapsed(EntitlementEnd { paid_until })
        }
        outbox::Event::MandateCreated {
            mandate,
            channel,
            plan,
        } => EventKind::MandateCreated(events::MandateEvent {
            mandate,
            channel,
            plan,
        }),
        outbox::Event::MandateCancelled {
            mandate,
            channel,
            plan,
        } => EventKind::MandateCancelled(events::MandateEvent {
            mandate,
            channel,
            plan,
        }),
        outbox::Event::MandateChargeFailed {
            mandate,
            channel,
            plan,
            reason,
        } => EventKind::MandateChargeFailed(events::MandateChargeFailed {
            mandate,
            channel,
            plan,
            reason,
        }),
        outbox::Event::DeviceRegistered { device } => {
            EventKind::DeviceRegistered(events::DeviceEvent { device })
        }
        outbox::Event::DeviceRemoved { device } => {
            EventKind::DeviceRemoved(events::DeviceEvent { device })
        }
        outbox::Event::AccountDeleting => EventKind::AccountDeleting,
        outbox::Event::AccountDeleted => EventKind::AccountDeleted,
        outbox::Event::CreditsLow { balance, currency } => {
            EventKind::CreditsLow(events::CreditsLow {
                balance: Money {
                    amount: balance,
                    currency,
                },
            })
        }
        outbox::Event::BillIssued {
            number,
            amount,
            currency,
            due_at,
        } => EventKind::BillIssued(events::BillIssued {
            number,
            amount: Money { amount, currency },
            due_at,
        }),
        outbox::Event::BillOverdue {
            number,
            amount,
            currency,
        } => EventKind::BillOverdue(events::BillOverdue {
            number,
            amount: Money { amount, currency },
        }),
        outbox::Event::MemberJoined {
            organization,
            name,
            reason,
        } => EventKind::MemberJoined(events::MemberEvent {
            organization,
            name,
            reason: member_reason(&reason),
        }),
        outbox::Event::MemberLeft {
            organization,
            name,
            reason,
        } => EventKind::MemberLeft(events::MemberEvent {
            organization,
            name,
            reason: member_reason(&reason),
        }),
        outbox::Event::SeatAssigned {
            organization,
            name,
            product,
            tier,
            reason,
        } => EventKind::SeatAssigned(events::SeatEvent {
            organization,
            name,
            product,
            tier,
            reason: seat_reason(&reason),
        }),
        outbox::Event::SeatRemoved {
            organization,
            name,
            product,
            tier,
            reason,
        } => EventKind::SeatRemoved(events::SeatEvent {
            organization,
            name,
            product,
            tier,
            reason: seat_reason(&reason),
        }),
    })
}

/// The reason of a membership event as stored (`invited`, ...); `other` for one this server
/// does not know.
fn member_reason(reason: &str) -> events::MemberReason {
    use events::MemberReason;
    match reason {
        "invited" => MemberReason::Invited,
        "payer" => MemberReason::Payer,
        "left" => MemberReason::Left,
        "removed" => MemberReason::Removed,
        "dissolved" => MemberReason::Dissolved,
        other => MemberReason::Other(Extension::named(other)),
    }
}

/// The reason of a seat event as stored (`assigned`, `taken_back`, ...); `other` for one this
/// server does not know.
fn seat_reason(reason: &str) -> events::SeatReason {
    use events::SeatReason;
    match reason {
        "assigned" => SeatReason::Assigned,
        "renewed" => SeatReason::Renewed,
        "taken_back" => SeatReason::TakenBack,
        "left" => SeatReason::Left,
        "removed" => SeatReason::Removed,
        "reduced" => SeatReason::Reduced,
        "lapsed" => SeatReason::Lapsed,
        "dissolved" => SeatReason::Dissolved,
        other => SeatReason::Other(Extension::named(other)),
    }
}

/// The `accounts` import: the account's public facts, never its email address or identities,
/// and its storage and quota.
pub struct EngineAccounts {
    pub pool: Pool,
    pub quotas: Quotas,
}

#[async_trait]
impl Accounts for EngineAccounts {
    async fn get(&self, account: AccountId) -> anyhow::Result<Option<Account>> {
        let Some(user) = users::by_id(&self.pool, account).await? else {
            return Ok(None);
        };
        let has_email = users::has_email(&self.pool, account).await?;
        let organization = hooks::holder_of(&self.pool, account)
            .await?
            .as_ref()
            .map(organization);
        Ok(Some(Account {
            id: user.id,
            username: user.username.as_str().to_owned(),
            display_name: user.display_name,
            created: user.created_at,
            has_email,
            // The server keeps no language per account: those that came from WeChat read
            // Chinese.
            language: if user.created_via == CreatedVia::WeChat {
                "zh"
            } else {
                "en"
            }
            .to_owned(),
            organization,
        }))
    }

    async fn storage(&self, account: AccountId) -> anyhow::Result<Option<Storage>> {
        if users::by_id(&self.pool, account).await?.is_none() {
            return Ok(None);
        }
        let status = self.quotas.status(account, db::unix_now()).await?;
        Ok(Some(Storage {
            files: status.usage.files,
            uploads: status.usage.uploads,
            quota: status.limit.bytes,
            read_only: status.read_only(),
            source: match status.limit.source {
                quota::Source::Own => QuotaSource::Admin,
                quota::Source::Tier { product, tier } => QuotaSource::Tier { product, tier },
                quota::Source::Default => QuotaSource::Default,
                quota::Source::Unlimited => QuotaSource::Unlimited,
            },
            grace: status.grace.map(|grace| Grace {
                reason: match grace.reason {
                    quota::Reason::Quota => GraceReason::Quota,
                    quota::Reason::Service => GraceReason::Service,
                    quota::Reason::Unfunded => GraceReason::Unfunded,
                },
                since: grace.since,
                ends_at: grace.ends_at,
            }),
        }))
    }
}

/// What the server does once a plugin's `revoke` recorded its refund: tell the account what the
/// refund changed beyond the order, as after an admin's refund (a mandate that an upgrade moved
/// goes back to the plan before, D50: a mail, and the mini program's `renewal_changed`). The
/// server's payment engine implements it; this crate cannot reach the mail or the mini program.
#[async_trait]
pub trait Refunded: Send + Sync {
    async fn refunded(&self, refund: &refunds::Refund);
}

/// Where the server installs its [`Refunded`] once it has built it. Until then, and in the
/// commands that load plugins outside the server, a mandate that moved back is only logged.
#[derive(Default)]
pub struct Refunds(OnceLock<Arc<dyn Refunded>>);

impl Refunds {
    /// Tells `refunded` of every refund a plugin records from now on; only the first call
    /// counts.
    pub fn install(&self, refunded: Arc<dyn Refunded>) {
        let _ = self.0.set(refunded);
    }

    async fn tell(&self, refund: &refunds::Refund) {
        match self.0.get() {
            Some(refunded) => refunded.refunded(refund).await,
            None => {
                if let Some(moved) = &refund.moved_back {
                    tracing::warn!(
                        mandate = moved.mandate.id,
                        order = refund.order_id,
                        "a mandate moved back from an upgrade a plugin revoked; nobody is told"
                    );
                }
            }
        }
    }
}

impl std::fmt::Debug for Refunds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refunds")
            .field("installed", &self.0.get().is_some())
            .finish()
    }
}

/// The `commerce` import: the plugin's own product, through the engine's entitlements, orders
/// and refunds. The host refuses `grant`, `set-seats` and `revoke` itself unless the product
/// has `allow_grant`; the audit log records them as the plugin's ([`Actor::Plugin`]).
pub struct EngineCommerce {
    pub pool: Pool,
    pub products: Arc<Products>,
    /// Told of the refunds of `revoke`.
    pub refunds: Arc<Refunds>,
}

fn entitlement(entitlement: &entitlements::Entitlement) -> Entitlement {
    // The tier gives way only when another one follows it.
    let next_tier = entitlement.next_tier.clone();
    Entitlement {
        plan: entitlement.plan.clone(),
        tier: entitlement.tier.clone(),
        paid_until: entitlement.paid_until,
        tier_until: next_tier.as_ref().map(|_| entitlement.tier_until),
        next_tier,
        trial: entitlement.trial,
        seats: seats_u32(entitlement.seats),
        perpetual: entitlement.perpetual,
        updates_until: entitlement.updates_until,
        licence_tier: entitlement.licence_tier.clone(),
        extra: String::new(),
    }
}

/// An order as the plugin sees it, of which refunds gave back `refunded`.
fn order(order: orders::Order, products: &Products, refunded: i64) -> Order {
    Order {
        id: order.id,
        number: order.number.clone(),
        kind: order_kind(hooks::OrderKind::of(&order, products)),
        plan: order.plan,
        quantity: seats_u32(order.quantity),
        channel: order.channel,
        channel_ref: order.channel_ref,
        price: Money {
            amount: order.amount,
            currency: order.currency.clone(),
        },
        status: match order.status {
            orders::Status::Pending => OrderStatus::Pending,
            orders::Status::Paid => OrderStatus::Paid,
            orders::Status::Refunded => OrderStatus::Refunded,
            orders::Status::Closed => OrderStatus::Closed,
        },
        refunded: Money {
            amount: refunded,
            currency: order.currency,
        },
        created: order.created_at,
        updated: order.updated_at,
        paid_at: order.paid_at,
    }
}

#[async_trait]
impl Commerce for EngineCommerce {
    async fn entitlement(
        &self,
        product: &str,
        account: AccountId,
    ) -> anyhow::Result<Option<Entitlement>> {
        let now = db::unix_now();
        Ok(
            entitlements::get(&self.pool, &self.products, account, product, now)
                .await?
                .as_ref()
                .map(entitlement),
        )
    }

    async fn orders(&self, product: &str, account: AccountId) -> anyhow::Result<Vec<Order>> {
        let mut refunded = std::collections::HashMap::<i64, i64>::new();
        for refund in refunds::of_user(&self.pool, account).await? {
            *refunded.entry(refund.order_id).or_default() += refund.amount;
        }
        let mut list: Vec<Order> = orders::of_user(&self.pool, account)
            .await?
            .into_iter()
            .filter(|each| each.product == product)
            .map(|each| {
                let given_back = refunded.get(&each.id).copied().unwrap_or(0);
                order(each, &self.products, given_back)
            })
            .collect();
        list.sort_by(|a, b| b.created.cmp(&a.created).then(b.id.cmp(&a.id)));
        Ok(list)
    }

    async fn grant(
        &self,
        product: &str,
        account: AccountId,
        plan: &str,
        reference: &str,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        let Some(config) = self.products.find(product) else {
            return Ok(Err(CommerceError::Invalid(
                "the product is not configured".to_owned(),
            )));
        };
        let Some(plan_config) = config.plan(plan) else {
            return Ok(Err(CommerceError::UnknownPlan(plan.to_owned())));
        };
        // Credits are bought, not granted: a top-up is a paid order's (as in the admin UI, the
        // command line and code batches).
        if plan_config.credits {
            return Ok(Err(CommerceError::Invalid(format!(
                "{plan} is a credits plan, which is bought, not granted"
            ))));
        }
        if reference.len() > MAX_REFERENCE_BYTES {
            return Ok(Err(CommerceError::Invalid(format!(
                "the reference is longer than {MAX_REFERENCE_BYTES} bytes"
            ))));
        }
        if users::by_id(&self.pool, account).await?.is_none() {
            return Ok(Err(CommerceError::UnknownAccount));
        }
        let new = NewGrant {
            source_ref: reference,
            ..NewGrant::of(config, plan_config, Source::Plugin, Actor::Plugin)
        };
        // Once per reference: a call repeated with the same one grants nothing again.
        match entitlements::grant_once(&self.pool, &self.products, account, &new, db::unix_now())
            .await
        {
            Ok((granted, _)) => Ok(Ok(entitlement(&granted))),
            Err(gono_server_core::Error::InvalidEntitlement(message)) => {
                Ok(Err(CommerceError::Invalid(message.to_owned())))
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn set_seats(
        &self,
        product: &str,
        account: AccountId,
        seats: u32,
    ) -> anyhow::Result<Result<Entitlement, CommerceError>> {
        if users::by_id(&self.pool, account).await?.is_none() {
            return Ok(Err(CommerceError::UnknownAccount));
        }
        let changed = entitlements::set_seats(
            &self.pool,
            &self.products,
            account,
            product,
            i64::from(seats),
            Actor::Plugin,
            db::unix_now(),
        )
        .await;
        match changed {
            Ok(Some(after)) => Ok(Ok(entitlement(&after))),
            Ok(None) => Ok(Err(CommerceError::Invalid(
                "the account has no entitlement to the product".to_owned(),
            ))),
            Err(gono_server_core::Error::InvalidEntitlement(message)) => {
                Ok(Err(CommerceError::Invalid(message.to_owned())))
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn revoke(&self, product: &str, id: i64) -> anyhow::Result<Result<(), CommerceError>> {
        match orders::get(&self.pool, id).await? {
            Some(order) if order.product == product => {}
            _ => return Ok(Err(CommerceError::UnknownOrder)),
        }
        let new = NewRefund {
            order_id: id,
            amount: 0,
            effect: Effect::Full,
            reason: "revoked by the product's plugin",
            actor: Actor::Plugin,
            origin: refunds::Origin::Plugin,
            admin: None,
            channel_ref: None,
            client_ip: None,
        };
        match refunds::refund(&self.pool, &self.products, &new, db::unix_now()).await? {
            Ok(refund) => {
                // A mandate the order's upgrade moved goes back, and the account is told.
                self.refunds.tell(&refund).await;
                Ok(Ok(()))
            }
            Err(refunds::Refusal::NotFound) => Ok(Err(CommerceError::UnknownOrder)),
            Err(refused) => Ok(Err(CommerceError::Invalid(refused.as_str().to_owned()))),
        }
    }
}
