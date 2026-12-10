//! The exports of loaded plugins, behind the [`Payment`] and [`Product`] traits.

use std::sync::Arc;

use async_trait::async_trait;
use wasmtime::component::InstancePre;

use super::Wasm;
use super::bindings::exports::gono::commerce::{
    adjust_grant, channel, handle, hooks, licence_claims, mandates, may_buy, on_event, receipts,
    redeem, redeem_foreign, top_up_bonus,
};
use super::imports::State;
use crate::events::Event;
use crate::payment_types::{
    Action, Error as PaymentError, Mandate, MandateReport, Method, MethodRequest,
    NotificationRequest, Notified, Order, Payer, ReceiptRequest, RefundRequest, Report,
    StorePurchase, Support,
};
use crate::product_types::{
    Bonus, Claim, CodeInfo, ForeignCode, Grant, Licence, Purchase, Request, Response, TopUp,
};
use crate::types::{AccountId, Refusal, Timestamp};
use crate::{CallError, Hooks, Inspection, LoadError, Payment, Plugin, Product, World};

/// Calls an export: `invoke!(wasm, "export", indices, |guest, store| guest.call_x(store, ...))`.
macro_rules! invoke {
    ($wasm:expr, $export:literal, $indices:expr, |$guest:ident, $store:ident| $call:expr) => {{
        let indices = $indices;
        $wasm
            .call($export, move |mut store, instance| {
                Box::pin(async move {
                    let result = async {
                        let $guest = indices.load(&mut store, &instance)?;
                        let $store = &mut store;
                        $call.await
                    }
                    .await;
                    (store, result)
                })
            })
            .await
    }};
}

/// The indices of an export the component has, or `None`.
fn export<T>(
    inspection: &Inspection,
    interface: &str,
    indices: impl FnOnce() -> wasmtime::Result<T>,
) -> Result<Option<T>, LoadError> {
    let prefix = format!("gono:commerce/{interface}@");
    if !inspection
        .exports
        .iter()
        .any(|name| name.starts_with(&prefix))
    {
        return Ok(None);
    }
    indices()
        .map(Some)
        .map_err(|error| LoadError::Invalid(format!("{error:#}")))
}

/// The hooks of a product plugin, by the names of their interfaces: what `hooks.implemented`
/// may list.
pub(crate) const HOOKS: [&str; 8] = [
    "may-buy",
    "adjust-grant",
    "licence-claims",
    "redeem",
    "redeem-foreign",
    "on-event",
    "handle",
    "top-up-bonus",
];

/// The first name of `implemented` that is no hook of [`HOOKS`]: a plugin built for a later
/// server, which has hooks this one would never call.
fn unknown_hook(implemented: &[String]) -> Option<&str> {
    implemented
        .iter()
        .map(String::as_str)
        .find(|name| !HOOKS.contains(name))
}

/// Wraps a loaded component in the plugin of its world.
pub(crate) async fn plugin(wasm: Arc<Wasm>, inspection: &Inspection) -> Result<Plugin, LoadError> {
    let pre: &InstancePre<State> = &wasm.pre;
    match inspection.world {
        World::Payment => {
            let channel = export(inspection, "channel", || channel::GuestIndices::new(pre))?
                .ok_or_else(|| {
                    LoadError::Invalid("a payment plugin without the `channel` export".into())
                })?;
            let receipts = export(inspection, "receipts", || receipts::GuestIndices::new(pre))?;
            let mandates = export(inspection, "mandates", || mandates::GuestIndices::new(pre))?;
            let plugin = WasmPayment {
                wasm: wasm.clone(),
                channel,
                receipts,
                mandates,
            };
            let payment = &plugin;
            wasm.trial(|mut store, instance| {
                Box::pin(async move {
                    let result = async {
                        payment.channel.load(&mut store, &instance)?;
                        if let Some(receipts) = &payment.receipts {
                            receipts.load(&mut store, &instance)?;
                        }
                        if let Some(mandates) = &payment.mandates {
                            mandates.load(&mut store, &instance)?;
                        }
                        Ok(())
                    }
                    .await;
                    (store, result)
                })
            })
            .await?;
            Ok(Plugin::Payment(Arc::new(plugin)))
        }
        World::Product => {
            let listing = export(inspection, "hooks", || hooks::GuestIndices::new(pre))?;
            let mut plugin = WasmProduct {
                may_buy: export(inspection, "may-buy", || may_buy::GuestIndices::new(pre))?,
                adjust_grant: export(inspection, "adjust-grant", || {
                    adjust_grant::GuestIndices::new(pre)
                })?,
                licence_claims: export(inspection, "licence-claims", || {
                    licence_claims::GuestIndices::new(pre)
                })?,
                redeem: export(inspection, "redeem", || redeem::GuestIndices::new(pre))?,
                redeem_foreign: export(inspection, "redeem-foreign", || {
                    redeem_foreign::GuestIndices::new(pre)
                })?,
                on_event: export(inspection, "on-event", || on_event::GuestIndices::new(pre))?,
                handle: export(inspection, "handle", || handle::GuestIndices::new(pre))?,
                top_up_bonus: export(inspection, "top-up-bonus", || {
                    top_up_bonus::GuestIndices::new(pre)
                })?,
                wasm: wasm.clone(),
            };
            let product = &plugin;
            let implemented = wasm
                .trial(|mut store, instance| {
                    Box::pin(async move {
                        let result = async {
                            if let Some(i) = &product.may_buy {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.adjust_grant {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.licence_claims {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.redeem {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.redeem_foreign {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.on_event {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.handle {
                                i.load(&mut store, &instance)?;
                            }
                            if let Some(i) = &product.top_up_bonus {
                                i.load(&mut store, &instance)?;
                            }
                            let Some(listing) = &listing else {
                                return Ok(None);
                            };
                            let guest = listing.load(&mut store, &instance)?;
                            let set = guest
                                .call_implemented(&mut store)
                                .await
                                .map_err(|error| error.context("`hooks.implemented` failed"))?;
                            Ok(Some(set))
                        }
                        .await;
                        (store, result)
                    })
                })
                .await?;
            if let Some(implemented) = implemented {
                plugin.narrow(&implemented)?;
            }
            Ok(Plugin::Product(Arc::new(plugin)))
        }
    }
}

struct WasmPayment {
    wasm: Arc<Wasm>,
    channel: channel::GuestIndices,
    receipts: Option<receipts::GuestIndices>,
    mandates: Option<mandates::GuestIndices>,
}

#[async_trait]
impl Payment for WasmPayment {
    fn id(&self) -> &str {
        &self.wasm.shared.id
    }

    async fn supports(&self) -> Result<Support, CallError> {
        invoke!(self.wasm, "supports", &self.channel, |guest, store| guest
            .call_supports(store))
    }

    async fn methods(&self, request: &MethodRequest) -> Result<Vec<Method>, CallError> {
        invoke!(self.wasm, "methods", &self.channel, |guest, store| guest
            .call_methods(store, request))
    }

    async fn create(
        &self,
        order: &Order,
        method: &str,
        return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, PaymentError>, CallError> {
        invoke!(self.wasm, "create", &self.channel, |guest, store| guest
            .call_create(store, order, method, return_url, payer))
    }

    async fn notification(&self, request: &NotificationRequest) -> Result<Notified, CallError> {
        invoke!(self.wasm, "notification", &self.channel, |guest, store| {
            guest.call_notification(store, request)
        })
    }

    async fn query(&self, order: &Order) -> Result<Result<Report, PaymentError>, CallError> {
        invoke!(self.wasm, "query", &self.channel, |guest, store| guest
            .call_query(store, order))
    }

    async fn close(&self, order: &Order) -> Result<Result<(), PaymentError>, CallError> {
        invoke!(self.wasm, "close", &self.channel, |guest, store| guest
            .call_close(store, order))
    }

    async fn refund(
        &self,
        order: &Order,
        refund: &RefundRequest,
    ) -> Result<Result<Report, PaymentError>, CallError> {
        invoke!(self.wasm, "refund", &self.channel, |guest, store| guest
            .call_refund(store, order, refund))
    }

    async fn receipt(
        &self,
        request: &ReceiptRequest,
        account: AccountId,
    ) -> Result<Result<Vec<StorePurchase>, Refusal>, CallError> {
        let Some(receipts) = &self.receipts else {
            return Ok(Err(Refusal {
                code: "unsupported".into(),
                message: "this channel takes no store receipts".into(),
            }));
        };
        invoke!(self.wasm, "receipt", receipts, |guest, store| guest
            .call_receipt(store, request, account))
    }

    async fn mandate_create(
        &self,
        mandate: &Mandate,
        first: Option<&Order>,
        method: Option<&str>,
        return_url: &str,
        payer: &Payer,
    ) -> Result<Result<Action, PaymentError>, CallError> {
        let Some(mandates) = &self.mandates else {
            return Ok(Err(PaymentError::Unsupported));
        };
        invoke!(self.wasm, "mandate-create", mandates, |guest, store| guest
            .call_mandate_create(
                store, mandate, first, method, return_url, payer
            ))
    }

    async fn mandate_charge(
        &self,
        mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Report, PaymentError>, CallError> {
        let Some(mandates) = &self.mandates else {
            return Ok(Err(PaymentError::Unsupported));
        };
        invoke!(self.wasm, "mandate-charge", mandates, |guest, store| guest
            .call_mandate_charge(store, mandate, order))
    }

    async fn mandate_notice(
        &self,
        mandate: &Mandate,
        order: &Order,
    ) -> Result<Result<Option<Timestamp>, PaymentError>, CallError> {
        let Some(mandates) = &self.mandates else {
            return Ok(Err(PaymentError::Unsupported));
        };
        invoke!(self.wasm, "mandate-notice", mandates, |guest, store| guest
            .call_mandate_notice(store, mandate, order))
    }

    async fn mandate_query(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<Option<MandateReport>, PaymentError>, CallError> {
        let Some(mandates) = &self.mandates else {
            return Ok(Err(PaymentError::Unsupported));
        };
        invoke!(self.wasm, "mandate-query", mandates, |guest, store| guest
            .call_mandate_query(store, mandate))
    }

    async fn mandate_cancel(
        &self,
        mandate: &Mandate,
    ) -> Result<Result<(), PaymentError>, CallError> {
        let Some(mandates) = &self.mandates else {
            return Ok(Err(PaymentError::Unsupported));
        };
        invoke!(self.wasm, "mandate-cancel", mandates, |guest, store| guest
            .call_mandate_cancel(store, mandate))
    }
}

struct WasmProduct {
    wasm: Arc<Wasm>,
    may_buy: Option<may_buy::GuestIndices>,
    adjust_grant: Option<adjust_grant::GuestIndices>,
    licence_claims: Option<licence_claims::GuestIndices>,
    redeem: Option<redeem::GuestIndices>,
    redeem_foreign: Option<redeem_foreign::GuestIndices>,
    on_event: Option<on_event::GuestIndices>,
    handle: Option<handle::GuestIndices>,
    top_up_bonus: Option<top_up_bonus::GuestIndices>,
}

impl WasmProduct {
    /// Keeps the hooks `hooks.implemented` lists by name and drops the others, so that the
    /// server neither calls them nor queues events without `on-event`. A hook listed must be
    /// exported, and a name that is no hook refuses the plugin.
    fn narrow(&mut self, implemented: &[String]) -> Result<(), LoadError> {
        if let Some(unknown) = unknown_hook(implemented) {
            return Err(LoadError::Invalid(format!(
                "`hooks.implemented` lists `{unknown}`, which is no hook of \
                 gono:commerce@1.0.0 (the hooks are {}); the plugin is built for a later server",
                HOOKS.join(", ")
            )));
        }
        fn keep<T>(
            indices: &mut Option<T>,
            implemented: &[String],
            name: &str,
        ) -> Result<(), LoadError> {
            if !implemented.iter().any(|listed| listed == name) {
                *indices = None;
            } else if indices.is_none() {
                return Err(LoadError::Invalid(format!(
                    "`hooks.implemented` lists `{name}`, which the component does not export"
                )));
            }
            Ok(())
        }
        keep(&mut self.may_buy, implemented, "may-buy")?;
        keep(&mut self.adjust_grant, implemented, "adjust-grant")?;
        keep(&mut self.licence_claims, implemented, "licence-claims")?;
        keep(&mut self.redeem, implemented, "redeem")?;
        keep(&mut self.redeem_foreign, implemented, "redeem-foreign")?;
        keep(&mut self.on_event, implemented, "on-event")?;
        keep(&mut self.handle, implemented, "handle")?;
        keep(&mut self.top_up_bonus, implemented, "top-up-bonus")
    }
}

#[async_trait]
impl Product for WasmProduct {
    fn id(&self) -> &str {
        &self.wasm.shared.id
    }

    fn hooks(&self) -> Hooks {
        Hooks {
            may_buy: self.may_buy.is_some(),
            adjust_grant: self.adjust_grant.is_some(),
            licence_claims: self.licence_claims.is_some(),
            redeem: self.redeem.is_some(),
            redeem_foreign: self.redeem_foreign.is_some(),
            on_event: self.on_event.is_some(),
            handle: self.handle.is_some(),
            top_up_bonus: self.top_up_bonus.is_some(),
        }
    }

    async fn may_buy(&self, purchase: &Purchase) -> Result<Result<(), Refusal>, CallError> {
        let Some(indices) = &self.may_buy else {
            return Ok(Ok(()));
        };
        invoke!(self.wasm, "may-buy", indices, |guest, store| guest
            .call_may_buy(store, purchase))
    }

    async fn adjust_grant(&self, grant: &Grant) -> Result<Grant, CallError> {
        let Some(indices) = &self.adjust_grant else {
            return Ok(grant.clone());
        };
        invoke!(self.wasm, "adjust-grant", indices, |guest, store| guest
            .call_adjust_grant(store, grant))
    }

    async fn licence_claims(&self, licence: &Licence) -> Result<Vec<Claim>, CallError> {
        let Some(indices) = &self.licence_claims else {
            return Ok(Vec::new());
        };
        invoke!(self.wasm, "licence-claims", indices, |guest, store| guest
            .call_licence_claims(store, licence))
    }

    async fn redeem(
        &self,
        code: &CodeInfo,
        grant: &Grant,
    ) -> Result<Result<Grant, Refusal>, CallError> {
        let Some(indices) = &self.redeem else {
            return Ok(Ok(grant.clone()));
        };
        invoke!(self.wasm, "redeem", indices, |guest, store| guest
            .call_redeem(store, code, grant))
    }

    async fn redeem_foreign(
        &self,
        code: &ForeignCode,
    ) -> Result<Result<Option<Grant>, Refusal>, CallError> {
        let Some(indices) = &self.redeem_foreign else {
            return Ok(Ok(None));
        };
        invoke!(self.wasm, "redeem-foreign", indices, |guest, store| guest
            .call_redeem_foreign(store, code))
    }

    async fn on_event(&self, event: &Event) -> Result<Result<(), String>, CallError> {
        let Some(indices) = &self.on_event else {
            return Ok(Ok(()));
        };
        invoke!(self.wasm, "on-event", indices, |guest, store| guest
            .call_on_event(store, event))
    }

    async fn handle(&self, request: &Request) -> Result<Response, CallError> {
        let Some(indices) = &self.handle else {
            return Ok(Response::NotFound);
        };
        invoke!(self.wasm, "handle", indices, |guest, store| guest
            .call_handle(store, request))
    }

    async fn top_up_bonus(&self, top_up: &TopUp) -> Result<Bonus, CallError> {
        let Some(indices) = &self.top_up_bonus else {
            return Ok(Bonus::default());
        };
        invoke!(self.wasm, "top-up-bonus", indices, |guest, store| guest
            .call_top_up_bonus(store, top_up))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implemented_names_only_hooks() {
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|&name| name.to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(unknown_hook(&names(&[])), None);
        assert_eq!(unknown_hook(&names(&HOOKS)), None);
        assert_eq!(
            unknown_hook(&names(&["may-buy", "on-refund", "handle"])),
            Some("on-refund")
        );
        // Names are the interfaces', not the Rust functions'.
        assert_eq!(unknown_hook(&names(&["may_buy"])), Some("may_buy"));
    }
}
