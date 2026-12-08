//! Product plugins (`world product`): implement [`Product`], whose every hook has the
//! server's default, and export it with [`export_product!`](crate::export_product).

// Generated code, outside the workspace's lints.
#[allow(clippy::all, clippy::mem_forget)]
#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "product",
        with: {
            "gono:commerce/types@1.0.0": crate::types,
            "gono:commerce/context@1.0.0": crate::context,
            "gono:commerce/log@1.0.0": crate::log,
            "gono:commerce/clock@1.0.0": crate::clock,
            "gono:commerce/random@1.0.0": crate::random,
            "gono:commerce/http@1.0.0": crate::http,
            "gono:commerce/crypto@1.0.0": crate::crypto,
            "gono:commerce/store@1.0.0": crate::store,
        },
        generate_all,
        additional_derives: [PartialEq, Eq],
        pub_export_macro: true,
        default_bindings_module: "::gono_plugin_sdk::product::bindings",
        runtime_path: "::gono_plugin_sdk::__private::wit_bindgen::rt",
        bitflags_path: "::gono_plugin_sdk::__private::wit_bindgen::rt::bitflags",
    });
}

pub use crate::types::Refusal;
pub use bindings::gono::commerce::{
    accounts, commerce,
    events::{
        BillIssued, BillOverdue, CreditsLow, DeviceEvent, EntitlementEnd, EntitlementGranted,
        Event, EventKind, MandateChargeFailed, MandateEvent, MemberEvent, MemberReason, OrderPaid,
        OrderRefunded, SeatEvent, SeatReason,
    },
    product_types::*,
};

/// The hooks of a product. Each has the default the server uses for a plugin without it.
pub trait Product {
    /// Before an order is placed: refuse it, or let it be (the default).
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        let _ = purchase;
        Ok(())
    }

    /// Before any grant: may change `months`, `days`, `seats` and `note`. Unchanged by default.
    fn adjust_grant(grant: Grant) -> Grant {
        grant
    }

    /// When a licence token is signed: fields to add. None by default.
    fn licence_claims(account: AccountId, device: Device) -> Vec<Claim> {
        let _ = (account, device);
        Vec::new()
    }

    /// A code of the engine was redeemed; `grant` is what it gives by itself (the default).
    fn redeem(code: CodeInfo, grant: Grant) -> Result<Grant, Refusal> {
        let _ = code;
        Ok(grant)
    }

    /// Text that is no code of the engine: `None` (the default) when it is not the plugin's
    /// either.
    fn redeem_foreign(text: String, account: AccountId) -> Result<Option<Grant>, Refusal> {
        let _ = (text, account);
        Ok(None)
    }

    /// An event of the product; an error is retried later. Nothing by default.
    fn on_event(event: Event) -> Result<(), String> {
        let _ = event;
        Ok(())
    }

    /// A request to `/products/<product>/x/<path>` or `/gono/v1/products/<product>/x/<path>`.
    /// `404` by default.
    fn handle(request: Request) -> Response {
        let _ = request;
        Response::NotFound
    }

    /// Before a paid top-up of prepaid credits is credited: credits to add for free, from 0 to
    /// the credits bought. None by default.
    fn top_up_bonus(top_up: TopUp) -> Bonus {
        let _ = top_up;
        Bonus {
            amount: 0,
            note: None,
        }
    }
}

/// Exports a type that implements [`Product`] as the plugin.
///
/// The component exports every hook, and tells the server which ones the plugin implements:
/// the server calls only those, and queues the product's events only for a plugin that
/// implements `on_event`. `export_product!(Plugin)` says every hook, so the server calls each
/// one and the defaults answer where `Plugin` keeps them. List the hooks the plugin overrides
/// instead, by the names of [`Product`]'s functions:
///
/// ```ignore
/// gono_plugin_sdk::export_product!(Plugin, hooks: [may_buy, on_event, handle]);
/// ```
///
/// A name that is no hook does not compile. A hook left out of the list is never called, even
/// if `Plugin` overrides it.
#[macro_export]
macro_rules! export_product {
    // The flag of each hook; anything else does not compile.
    (@hook may_buy) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::MAY_BUY
    };
    (@hook adjust_grant) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::ADJUST_GRANT
    };
    (@hook licence_claims) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::LICENCE_CLAIMS
    };
    (@hook redeem) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::REDEEM
    };
    (@hook redeem_foreign) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::REDEEM_FOREIGN
    };
    (@hook on_event) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::ON_EVENT
    };
    (@hook handle) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::HANDLE
    };
    (@hook top_up_bonus) => {
        $crate::product::bindings::exports::gono::commerce::hooks::HookSet::TOP_UP_BONUS
    };
    (@hook $other:ident) => {
        ::core::compile_error!(::core::concat!(
            "`",
            ::core::stringify!($other),
            "` is no hook of a product plugin; the hooks are may_buy, adjust_grant, \
             licence_claims, redeem, redeem_foreign, on_event, handle and top_up_bonus"
        ))
    };
    ($ty:ty $(,)?) => {
        $crate::export_product!(
            $ty,
            hooks: [
                may_buy,
                adjust_grant,
                licence_claims,
                redeem,
                redeem_foreign,
                on_event,
                handle,
                top_up_bonus
            ]
        );
    };
    ($ty:ty, hooks: [$($hook:ident),* $(,)?] $(,)?) => {
        #[doc(hidden)]
        pub struct __GonoProduct;

        const _: () = {
            use $crate::product::{Product as _, bindings::exports::gono::commerce as exports};

            impl exports::hooks::Guest for __GonoProduct {
                fn implemented() -> exports::hooks::HookSet {
                    exports::hooks::HookSet::empty() $(| $crate::export_product!(@hook $hook))*
                }
            }

            impl exports::may_buy::Guest for __GonoProduct {
                fn may_buy(
                    purchase: $crate::product::Purchase,
                ) -> ::std::result::Result<(), $crate::types::Refusal> {
                    <$ty as $crate::product::Product>::may_buy(purchase)
                }
            }

            impl exports::adjust_grant::Guest for __GonoProduct {
                fn adjust_grant(grant: $crate::product::Grant) -> $crate::product::Grant {
                    <$ty as $crate::product::Product>::adjust_grant(grant)
                }
            }

            impl exports::licence_claims::Guest for __GonoProduct {
                fn licence_claims(
                    account: $crate::types::AccountId,
                    device: $crate::product::Device,
                ) -> ::std::vec::Vec<$crate::product::Claim> {
                    <$ty as $crate::product::Product>::licence_claims(account, device)
                }
            }

            impl exports::redeem::Guest for __GonoProduct {
                fn redeem(
                    code: $crate::product::CodeInfo,
                    grant: $crate::product::Grant,
                ) -> ::std::result::Result<$crate::product::Grant, $crate::types::Refusal> {
                    <$ty as $crate::product::Product>::redeem(code, grant)
                }
            }

            impl exports::redeem_foreign::Guest for __GonoProduct {
                fn redeem_foreign(
                    text: ::std::string::String,
                    account: $crate::types::AccountId,
                ) -> ::std::result::Result<
                    ::std::option::Option<$crate::product::Grant>,
                    $crate::types::Refusal,
                > {
                    <$ty as $crate::product::Product>::redeem_foreign(text, account)
                }
            }

            impl exports::on_event::Guest for __GonoProduct {
                fn on_event(
                    event: $crate::product::Event,
                ) -> ::std::result::Result<(), ::std::string::String> {
                    <$ty as $crate::product::Product>::on_event(event)
                }
            }

            impl exports::handle::Guest for __GonoProduct {
                fn handle(request: $crate::product::Request) -> $crate::product::Response {
                    <$ty as $crate::product::Product>::handle(request)
                }
            }

            impl exports::top_up_bonus::Guest for __GonoProduct {
                fn top_up_bonus(top_up: $crate::product::TopUp) -> $crate::product::Bonus {
                    <$ty as $crate::product::Product>::top_up_bonus(top_up)
                }
            }

            $crate::product::bindings::export!(__GonoProduct with_types_in $crate::product::bindings);
        };
    };
}

/// A page of `blocks` with status `200`.
pub fn page(title: impl Into<String>, blocks: Vec<Block>) -> Response {
    Response::Page(Page {
        title: title.into(),
        status: 200,
        blocks,
    })
}

/// A JSON answer: `body` serialized.
pub fn json<T: serde::Serialize>(status: u16, body: &T) -> Response {
    Response::Json(JsonResponse {
        status,
        body: serde_json::to_string(body).unwrap_or_else(|_| "null".to_owned()),
    })
}

/// A block of Markdown.
pub fn markdown(text: impl Into<String>) -> Block {
    Block::Markdown(text.into())
}

/// A notice block.
pub fn notice(kind: NoticeKind, text: impl Into<String>) -> Block {
    Block::Notice(Notice {
        kind,
        text: text.into(),
    })
}
