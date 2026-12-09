# Template T1: a subscription licence

An app sells its paid features for a period: plans by the month or the year, of one or more tiers,
on a number of devices at once. Buyers pay on the account pages (or in the WeChat mini program),
redeem activation codes, try the product for free once, and the app checks its licence token
offline. The engine does all of that from the configuration; an optional plugin adds what such a
product usually wants on top.

```text
subscription-licence/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-app/          # its public pages ([pages]): home, how to cancel, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
```

## What the plugin adds

The plugin in `plugin/` is optional. Without it the template works as described above, and the
licence tokens carry the engine's fields only: no limit on paying ahead, no first-order bonus, no
webhook, and no licence page or status endpoint. To go without it, leave out `plugin`,
`plugin_sha256`, `http_hosts`, `keys` and the `[products.my-app.settings]` tables of
`gono-cloud.toml`: they are for a product with a plugin. With it, every part is off until its
setting is set in `[products.<slug>.settings]`:

| Setting | Hook | What it does |
| --- | --- | --- |
| `claims.<tier>` | `licence-claims` | Fields the licence tokens of that tier carry beside the engine's, such as `edition = "pro"`. The app reads them from its verified token. |
| `max_days_ahead` | `may-buy` | An account paid more than that many days ahead cannot buy the same plan again yet ("paid-ahead"). Other plans, upgrades included, are not held back. |
| `first_order_days` | `adjust-grant` | An account's first paid order adds that many days (and a note in the audit log). |
| `webhook_url` | `on-event` | Every event of the product is posted there as JSON, signed with HMAC-SHA256 under the key `webhook` (`X-Gono-Signature`, hex) when the product has that key. A failure is retried by the server, for up to 7 days. Its host goes in `http_hosts`. |
| `help_url` | `handle` | A link on the licence page. |

`handle` also serves:

- `/products/<slug>/x/`: the signed-in account's plan, its end, its seats and its paid orders,
  with links to buy or renew, to redeem a code and manage devices, and to the help.
- `GET /gono/v1/products/<slug>/x/status` with the app's device password (as on the account API):
  `{"plan", "tier", "paid_until", "seats", "active"}` of the account.

A webhook's body:

```json
{"id": 41, "account": 2, "at": 1800000000, "kind": "entitlement.granted",
 "facts": {"plan": "pro-year", "tier": "pro", "reference": "17",
           "paid_until": 1831536000, "seats": 5}}
```

`reference` is what the grant came from: the order's id for an order (`order` in the facts of its
`order.paid`), the batch's name for a code. `kind` is one of `order.paid`, `order.refunded`,
`entitlement.granted`, `entitlement.ending`, `entitlement.lapsed`, `mandate.created`,
`mandate.cancelled`, `mandate.charge_failed`, `device.registered`, `device.removed`,
`account.deleting`, `account.deleted`, `credits.low`, `bill.issued`, `bill.overdue`,
`member.joined`, `member.left`, `seat.assigned` and `seat.removed`. The facts of the last four
name the `organization` (its id) and its `name` and give the `reason` (`invited`, `payer`,
`left`, `removed` or `dissolved` of a member; `assigned`, `renewed`, `taken_back`, `left`,
`removed`, `reduced`, `lapsed` or `dissolved` of a seat); a seat's also its `product` and
`tier`. An event
may come twice (after a failure the server could not see): `X-Gono-Event` (the same as `id`)
tells.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-app` in
   `gono-cloud.toml`, the folder `pages/my-app` and the links in its pages.
2. Give the plugin a `plugin/Cargo.toml` of its own, under your crate's name. The one here takes
   its version, edition, dependencies and lints from this repository's workspace, which a copy
   does not have; the SDK is not on crates.io and comes from the server's release:

   ```toml
   [package]
   name = "my-app"
   version = "0.1.0"
   edition = "2024"

   [lib]
   crate-type = ["cdylib"]

   [dependencies]
   # The tag of the server release the plugin is for.
   gono-plugin-sdk = { git = "https://github.com/gonolab/gono.cloud", tag = "server-vX.Y.Z", features = ["product"] }
   serde = { version = "1", features = ["derive"] }
   serde_json = "1"
   ```
3. Change the plugin where your product differs: its texts, its page, another rule in `may_buy`,
   a hook more (`redeem` and `redeem-foreign` keep their defaults here; the example product in
   `crates/plugins/example-product` has partner codes). The server calls only the hooks listed
   in `export_product!` at the end of `lib.rs`: add a hook you implement there, and take
   `on_event` out if you need no webhook, so that the product's events are not even queued.
4. Build it and pin the component:

   ```sh
   rustup target add wasm32-wasip2
   cargo build --release --target wasm32-wasip2
   gono-cloud plugin check target/wasm32-wasip2/release/my_app.wasm
   ```

   Copy the `.wasm` next to the configuration (`plugins/my-app.wasm`) and its SHA-256 into
   `plugin_sha256`.
5. Add the tables of `gono-cloud.toml` to the server's configuration, with your plans and prices,
   and the pages to `[pages] dir`. `gono-cloud config check` shows the plugin, its exports and
   its hosts; `gono-cloud plugin reload` (or SIGHUP) loads a new build without a restart.

The plugin keeps no state of its own: whether an order is an account's first comes from the
account's orders, so it stays well inside the plugin store's limits however many accounts buy.
Its tests run natively (`cargo test`) for its helpers; the server's repository loads the built
component with fake services in `crates/server/plugins/tests/template.rs`.
