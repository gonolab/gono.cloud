//! Payment plugins (`world payment`): implement [`Channel`] and export it with
//! [`export_payment!`](crate::export_payment). Receipts and mandates are optional: say so in
//! [`Channel::supports`] and implement their functions.

// Generated code, outside the workspace's lints.
#[allow(clippy::all, clippy::mem_forget)]
#[doc(hidden)]
pub mod bindings {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "payment",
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
        default_bindings_module: "::gono_plugin_sdk::payment::bindings",
        runtime_path: "::gono_plugin_sdk::__private::wit_bindgen::rt",
        bitflags_path: "::gono_plugin_sdk::__private::wit_bindgen::rt::bitflags",
    });
}

pub use bindings::gono::commerce::{payment_types::*, wechat};

/// A payment channel.
pub trait Channel {
    /// What the channel does beyond one-time payments: nothing by default.
    fn supports() -> Support {
        Support {
            receipts: false,
            mandates: false,
            bills: false,
        }
    }

    /// The methods that fit `client`, best first.
    fn methods(client: Client, language: String) -> Vec<Method>;

    /// Starts paying `order` with `method`.
    fn create(
        order: Order,
        method: String,
        return_url: String,
        payer: Payer,
    ) -> Result<Action, Error>;

    /// Verifies and reads a notification of the channel.
    fn notification(notification: NotificationRequest) -> Notified;

    /// Where `order` stands at the channel.
    fn query(order: Order) -> Result<Report, Error>;

    /// Closes `order` at the channel.
    fn close(order: Order) -> Result<(), Error>;

    /// Refunds part or all of `order`.
    fn refund(order: Order, refund: RefundRequest) -> Result<Report, Error>;

    /// Verifies a store receipt (with `receipts` in [`Support`]).
    fn receipt(receipt: ReceiptRequest, account: AccountId) -> Result<Vec<StorePurchase>, Refusal> {
        let _ = (receipt, account);
        Err(Refusal {
            code: "unsupported".to_owned(),
            message: "This channel takes no receipts.".to_owned(),
        })
    }

    /// Starts signing an auto-renewal (with `mandates` in [`Support`]).
    fn mandate_create(
        mandate: Mandate,
        first: Option<Order>,
        return_url: String,
        payer: Payer,
    ) -> Result<Action, Error> {
        let _ = (mandate, first, return_url, payer);
        Err(Error::Unsupported)
    }

    /// Tells the buyer of the coming charge of `order` (with `mandates` in [`Support`]):
    /// when the charge may be made at the earliest, or `None` (the default) for at once.
    fn mandate_notice(
        mandate: Mandate,
        order: Order,
    ) -> Result<Option<crate::types::Timestamp>, Error> {
        let _ = (mandate, order);
        Ok(None)
    }

    /// Charges a signed auto-renewal (with `mandates` in [`Support`]).
    fn mandate_charge(mandate: Mandate, order: Order) -> Result<Report, Error> {
        let _ = (mandate, order);
        Err(Error::Unsupported)
    }

    /// Where an auto-renewal stands at the channel (with `mandates` in [`Support`]); `None`
    /// while it is not signed.
    fn mandate_query(mandate: Mandate) -> Result<Option<MandateReport>, Error> {
        let _ = mandate;
        Err(Error::Unsupported)
    }

    /// Cancels a signed auto-renewal (with `mandates` in [`Support`]).
    fn mandate_cancel(mandate: Mandate) -> Result<(), Error> {
        let _ = mandate;
        Err(Error::Unsupported)
    }
}

/// Exports a type that implements [`Channel`] as the plugin.
#[macro_export]
macro_rules! export_payment {
    ($ty:ty) => {
        #[doc(hidden)]
        pub struct __GonoPayment;

        const _: () = {
            use $crate::payment::{Channel as _, bindings::exports::gono::commerce as exports};
            use $crate::payment as p;

            impl exports::channel::Guest for __GonoPayment {
                fn supports() -> p::Support {
                    <$ty as p::Channel>::supports()
                }
                fn methods(
                    client: $crate::types::Client,
                    language: ::std::string::String,
                ) -> ::std::vec::Vec<p::Method> {
                    <$ty as p::Channel>::methods(client, language)
                }
                fn create(
                    order: p::Order,
                    method: ::std::string::String,
                    return_url: ::std::string::String,
                    payer: p::Payer,
                ) -> ::std::result::Result<p::Action, p::Error> {
                    <$ty as p::Channel>::create(order, method, return_url, payer)
                }
                fn notification(notification: p::NotificationRequest) -> p::Notified {
                    <$ty as p::Channel>::notification(notification)
                }
                fn query(order: p::Order) -> ::std::result::Result<p::Report, p::Error> {
                    <$ty as p::Channel>::query(order)
                }
                fn close(order: p::Order) -> ::std::result::Result<(), p::Error> {
                    <$ty as p::Channel>::close(order)
                }
                fn refund(
                    order: p::Order,
                    refund: p::RefundRequest,
                ) -> ::std::result::Result<p::Report, p::Error> {
                    <$ty as p::Channel>::refund(order, refund)
                }
            }

            impl exports::receipts::Guest for __GonoPayment {
                fn receipt(
                    receipt: p::ReceiptRequest,
                    account: $crate::types::AccountId,
                ) -> ::std::result::Result<::std::vec::Vec<p::StorePurchase>, $crate::types::Refusal>
                {
                    <$ty as p::Channel>::receipt(receipt, account)
                }
            }

            impl exports::mandates::Guest for __GonoPayment {
                fn mandate_create(
                    mandate: p::Mandate,
                    first: ::std::option::Option<p::Order>,
                    return_url: ::std::string::String,
                    payer: p::Payer,
                ) -> ::std::result::Result<p::Action, p::Error> {
                    <$ty as p::Channel>::mandate_create(mandate, first, return_url, payer)
                }
                fn mandate_notice(
                    mandate: p::Mandate,
                    order: p::Order,
                ) -> ::std::result::Result<
                    ::std::option::Option<$crate::types::Timestamp>,
                    p::Error,
                > {
                    <$ty as p::Channel>::mandate_notice(mandate, order)
                }
                fn mandate_charge(
                    mandate: p::Mandate,
                    order: p::Order,
                ) -> ::std::result::Result<p::Report, p::Error> {
                    <$ty as p::Channel>::mandate_charge(mandate, order)
                }
                fn mandate_query(
                    mandate: p::Mandate,
                ) -> ::std::result::Result<::std::option::Option<p::MandateReport>, p::Error>
                {
                    <$ty as p::Channel>::mandate_query(mandate)
                }
                fn mandate_cancel(mandate: p::Mandate) -> ::std::result::Result<(), p::Error> {
                    <$ty as p::Channel>::mandate_cancel(mandate)
                }
            }

            $crate::payment::bindings::export!(__GonoPayment with_types_in $crate::payment::bindings);
        };
    };
}

/// An answer to a notification: `status` with a JSON body.
pub fn json_answer(status: u16, body: &serde_json::Value) -> Answer {
    Answer {
        status,
        content_type: "application/json".to_owned(),
        body: body.to_string().into_bytes(),
    }
}

/// A notification's answer with no reports, purchases or mandates.
pub fn notified(answer: Answer) -> Notified {
    Notified {
        reports: Vec::new(),
        purchases: Vec::new(),
        mandates: Vec::new(),
        answer,
    }
}

/// The value of header `name` (lower case) of a notification, if it was sent.
pub fn header<'a>(notification: &'a NotificationRequest, name: &str) -> Option<&'a str> {
    notification
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}
