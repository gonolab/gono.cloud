//! A product plugin for the plugin host's own tests: it overrides four hooks but lists only
//! `may-buy` and `handle` as implemented, and each hook it overrides answers in a way the
//! default does not, so that a test sees which ones ran. Not built in: the tests load the
//! component file (`GONO_PLUGIN_WASM_GONO_PLUGIN_TEST_PRODUCT`).

use gono_plugin_sdk::product::{Event, Grant, Product, Purchase, Request, Response, json};
use gono_plugin_sdk::types::{AccountId, Refusal};

struct Partial;

fn ran(hook: &str) -> Refusal {
    Refusal {
        code: "ran".to_owned(),
        message: format!("{hook} ran"),
    }
}

impl Product for Partial {
    /// Listed: refuses every purchase.
    fn may_buy(_purchase: Purchase) -> Result<(), Refusal> {
        Err(ran("may-buy"))
    }

    /// Listed: answers every request with JSON.
    fn handle(request: Request) -> Response {
        json(200, &request.path)
    }

    /// Not listed: the server never calls it, so the product gets no events.
    fn on_event(_event: Event) -> Result<(), String> {
        Err("on-event ran".to_owned())
    }

    /// Not listed either.
    fn redeem_foreign(_text: String, _account: AccountId) -> Result<Option<Grant>, Refusal> {
        Err(ran("redeem-foreign"))
    }
}

gono_plugin_sdk::export_product!(Partial, hooks: [may_buy, handle]);
