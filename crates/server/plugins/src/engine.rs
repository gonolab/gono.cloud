//! The engine and the product plugins, both ways: the hooks the commerce engine calls
//! ([`gono_server_core::hooks::Hooks`]) answered by the loaded plugins ([`PluginHooks`]), and
//! the `accounts` and `commerce` imports answered by the engine ([`EngineAccounts`],
//! [`EngineCommerce`]).
//!
//! The server builds them in this order: an empty [`Plugins`], the hooks over it installed in
//! the product registry, the registry shared, the host with these services, and then the
//! plugins loaded into the [`Plugins`] the hooks already hold.

use std::sync::Arc;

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
    events::{self, EntitlementEnd, EventKind},
    product_types::{Bonus, Claim, CodeInfo, Device, Grant, GrantSource, Purchase, TopUp},
    services::{
        Account, Accounts, Commerce, CommerceError, Entitlement, Grace, GraceReason, Order,
        OrderStatus, QuotaSource, Storage,
    },
    types::{AccountId, Client, Money, Organization, Refusal},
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

/// The plugin's client of the engine's.
pub fn client(client: hooks::Client) -> Client {
    match client {
        hooks::Client::Browser => Client::Browser,
        hooks::Client::MobileBrowser => Client::MobileBrowser,
        hooks::Client::WechatBrowser => Client::WechatBrowser,
        hooks::Client::MiniProgram => Client::MiniProgram,
        hooks::Client::App => Client::App,
    }
}

fn grant_source(source: Source) -> GrantSource {
    match source {
        Source::Admin => GrantSource::Admin,
        Source::Code => GrantSource::Code,
        Source::Order => GrantSource::Order,
        Source::Trial => GrantSource::Trial,
        Source::Plugin => GrantSource::Plugin,
        Source::Store => GrantSource::Store,
    }
}

fn grant_source_named(name: &str) -> GrantSource {
    match name {
        "code" => GrantSource::Code,
        "order" => GrantSource::Order,
        "trial" => GrantSource::Trial,
        "plugin" => GrantSource::Plugin,
        "store" => GrantSource::Store,
        _ => GrantSource::Admin,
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
        reference: draft.reference.clone(),
        note: draft.note.clone(),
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
            plan: purchase.plan.clone(),
            tier: purchase.tier.clone(),
            channel: purchase.channel.clone(),
            price: Money {
                amount: purchase.amount,
                currency: purchase.currency.clone(),
            },
            client: client(purchase.client),
            organization: purchase.organization.as_ref().map(organization),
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
    ) -> Result<Result<Option<hooks::Draft>, hooks::Refusal>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Ok(None));
        };
        match plugin.redeem_foreign(text, user_id).await {
            Ok(Ok(Some(grant))) => Ok(Ok(Some(hooks::Draft {
                user_id,
                plan: grant.plan,
                tier: grant.tier,
                months: grant.months,
                days: grant.days,
                seats: i64::from(grant.seats),
                source: Source::Plugin,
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
        };
        match plugin.top_up_bonus(&asked).await {
            Ok(Bonus { amount, note }) => Ok(hooks::Bonus { amount, note }),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn licence_claims(
        &self,
        product: &str,
        user_id: i64,
        device: &hooks::Device,
    ) -> Result<Vec<hooks::Claim>, String> {
        let Some(plugin) = self.plugin(product) else {
            return Ok(Vec::new());
        };
        let device = Device {
            id: device.id,
            name: device.name.clone(),
            platform: device.platform.clone(),
        };
        match plugin.licence_claims(user_id, &device).await {
            Ok(claims) => Ok(claims
                .into_iter()
                .map(|Claim { name, value }| hooks::Claim { name, value })
                .collect()),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// The event a queued one is for its plugin; `None` for a kind this server cannot read.
pub fn event_of(queued: &outbox::Queued) -> Option<events::Event> {
    let kind = match queued.event.clone()? {
        outbox::Event::OrderPaid {
            order,
            number,
            plan,
            amount,
            currency,
            channel,
        } => EventKind::OrderPaid(events::OrderPaid {
            order,
            number,
            plan,
            price: Money { amount, currency },
            channel,
        }),
        outbox::Event::OrderRefunded {
            order,
            number,
            amount,
            currency,
            full,
        } => EventKind::OrderRefunded(events::OrderRefunded {
            order,
            number,
            refund: Money { amount, currency },
            full,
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
            reason: member_reason(&reason)?,
        }),
        outbox::Event::MemberLeft {
            organization,
            name,
            reason,
        } => EventKind::MemberLeft(events::MemberEvent {
            organization,
            name,
            reason: member_reason(&reason)?,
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
            reason: seat_reason(&reason)?,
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
            reason: seat_reason(&reason)?,
        }),
    };
    Some(events::Event {
        id: queued.id,
        account: queued.user_id,
        at: queued.at,
        kind,
    })
}

/// The reason of a membership event as stored (`invited`, ...); `None` for one this server
/// does not know.
fn member_reason(reason: &str) -> Option<events::MemberReason> {
    use events::MemberReason;
    Some(match reason {
        "invited" => MemberReason::Invited,
        "payer" => MemberReason::Payer,
        "left" => MemberReason::Left,
        "removed" => MemberReason::Removed,
        "dissolved" => MemberReason::Dissolved,
        _ => return None,
    })
}

/// The reason of a seat event as stored (`assigned`, `taken_back`, ...); `None` for one this
/// server does not know.
fn seat_reason(reason: &str) -> Option<events::SeatReason> {
    use events::SeatReason;
    Some(match reason {
        "assigned" => SeatReason::Assigned,
        "renewed" => SeatReason::Renewed,
        "taken_back" => SeatReason::TakenBack,
        "left" => SeatReason::Left,
        "removed" => SeatReason::Removed,
        "reduced" => SeatReason::Reduced,
        "lapsed" => SeatReason::Lapsed,
        "dissolved" => SeatReason::Dissolved,
        _ => return None,
    })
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

/// The `commerce` import: the plugin's own product, through the engine's entitlements, orders
/// and refunds. The host refuses `grant`, `set-seats` and `revoke` itself unless the product
/// has `allow_grant`; the audit log records them as the plugin's ([`Actor::Plugin`]).
pub struct EngineCommerce {
    pub pool: Pool,
    pub products: Arc<Products>,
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
    }
}

fn order(order: orders::Order) -> Order {
    Order {
        id: order.id,
        number: order.number,
        plan: order.plan,
        channel: order.channel,
        channel_ref: order.channel_ref,
        price: Money {
            amount: order.amount,
            currency: order.currency,
        },
        status: match order.status {
            orders::Status::Pending => OrderStatus::Pending,
            orders::Status::Paid => OrderStatus::Paid,
            orders::Status::Refunded => OrderStatus::Refunded,
            orders::Status::Closed => OrderStatus::Closed,
        },
        created: order.created_at,
        updated: order.updated_at,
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
        let mut list: Vec<Order> = orders::of_user(&self.pool, account)
            .await?
            .into_iter()
            .filter(|each| each.product == product)
            .map(order)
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
        match entitlements::grant(&self.pool, &self.products, account, &new, db::unix_now()).await {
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
            admin: None,
            channel_ref: None,
            client_ip: None,
        };
        match refunds::refund(&self.pool, &self.products, &new, db::unix_now()).await? {
            Ok(_) => Ok(Ok(())),
            Err(refunds::Refusal::NotFound) => Ok(Err(CommerceError::UnknownOrder)),
            Err(refused) => Ok(Err(CommerceError::Invalid(refused.as_str().to_owned()))),
        }
    }
}
