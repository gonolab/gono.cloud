# Template T5: metered usage

A cloud sells usage: bytes relayed at the full rate, bytes downloaded, storage by the day and
requests. Accounts top up prepaid credits that their usage spends by the hour, or an admin lets
an account pay afterwards on a monthly bill. A monthly plan can include an allowance of each meter.
The engine does all of it from the configuration; an optional plugin alerts the operator to low
credits and to bills issued or overdue.

```text
metered-usage/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-cloud/        # its public pages ([pages]): home, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
```

## How usage is charged

- **Four meters**, counted per account by every instance and written every minute:
  - `relay_bytes`: bytes relayed between the account's devices at the full rate (the limited
    rate is free);
  - `download_bytes`: bytes downloaded over WebDAV, the web file UI and direct links (counted
    for the account that downloads) and from S3 (counted for the bucket's owner, anonymous
    downloads included);
  - `storage_gb_days`: what the account stores, sampled every hour and charged in GB-days (a GB
    stored for a day);
  - `requests`: requests of S3 (counted for the bucket's owner, or the access key's account), of
    WebDAV and the Nextcloud apps, and of the web file UI.
- **Prices** are per unit (`unit`) in each currency of the sale; its `utc_offset` decides where
  a month starts.
- **Every hour** the server charges the hours that ended. Fractions of a cent are carried to the
  next hour, so nothing is lost or charged twice.
- **The monthly plan's allowance** (`included`) is free each month while a plan of the product
  runs: bytes of traffic, requests, and GB-days of storage (`"300 GB-days"`: 10 GB kept for a
  month of 30 days).
- **Services**: while its usage is paid for (credits left, or postpaid within its cap), an
  account may use the product's `services` (here the web files, WebDAV, S3 and the relay)
  without an admin switching them on. Every account with credits or a bill keeps the free tier:
  direct connections, with the relay at its limited rate. An admin's switches always hold.
- **Prepaid credits**: a paid order of a `credits = true` plan adds its list price to the
  account's credits. An account keeps one currency. When the credits run low (below a fifth of
  the last top-up) its user is told once, by mail and the `credits-low` event; once they are
  spent, the metered services fall to their free tier: the relay at its limited rate, and the
  file services closed (the files kept, with the grace period and notices of storage quotas).
  A top-up opens them again at once.
- **Postpaid bills**: an admin lets an account pay afterwards (the user page of the admin UI),
  with an optional cap a month. Its usage goes on a bill per month, issued when the month ends
  (`bill-issued`, a mail) and due `[billing] due_days` later; a reminder goes out a day before.
  A bill not paid by then is overdue (`bill-overdue`): the product's metered services fall to
  their free tier until it is paid, for the accounts that billing account pays for; what a plan
  or an admin's switch grants stays. Usage beyond the cap is not billed, and the account falls to its free tier for the
  rest of the month. Bills are paid like orders, on the account's billing page or in the mini
  program.
- **Refunds**: refunding a top-up takes its credits back (the balance may go below zero); a full
  refund of a bill's order reopens the bill.
- **Deleting an account**: an unpaid bill stops it; the credits left are forfeited, and usage not
  yet billed is not charged. The ledger and the bills are kept without the account for
  `[billing] retention_years`, as orders are.

`docs/deployment.md` ("Metered usage") has the details.

## Several metered products

A server may sell several products with meters, each paid for on its own: its own credits (and
currency), its own postpaid terms, cap and bills. Each meters the usage of the services it
grants (`services`): the relay's traffic for `relay_bytes`, and the downloads and requests of the
web files, WebDAV and S3, each by the service they went through. So that usage is charged once,
no two products with meters may grant the same metered service, and only one may meter storage
(an account's storage is one amount over the file services); `gono-cloud config check` refuses
the rest. To sell relaying apart from storage, for example, split this product in two:

```toml
[products.my-cloud]
services = ["files", "webdav", "s3"]      # download_bytes, storage_gb_days, requests

[products.my-relay]
services = ["relay"]                      # relay_bytes
```

Each gets its own sale, credits plans and meters; an overdue bill or spent credits of one take
only its own services to the free tier.

## What the plugin adds

The plugin in `plugin/` is optional. Without it the template works as described above: the
account is told of low credits and of its bills by mail, and the operator sees them in the admin
UI. With it, `on-event` posts the product's `credits-low`, `bill-issued` and `bill-overdue` to an
address of the operator's as well, off until its setting is set in `[products.my-cloud.settings]`:

| Setting | What it does |
| --- | --- |
| `alert_url` | Where the alerts go: an `https://` URL whose host is in the product's `http_hosts`. Each is signed with HMAC-SHA256 under the product's key `alerts` when it has one (`X-Gono-Signature`, hex; `X-Gono-Event` is its `id`). |
| `alert_kinds` | The kinds posted, by the names of the alert's `kind`: `credits.low`, `bill.issued` and `bill.overdue`, such as `["bill.overdue"]`; all three without it. An event's name such as `bill-overdue` matches none, and nothing is posted. |
| `alert_language` | The language of `text`: `en` (the default) or `zh`. |

An alert's body:

```json
{"id": 41, "at": 1800000000, "kind": "bill.issued", "product": "my-cloud",
 "account": {"id": 9, "username": "org-7-k3m9q2xa", "display_name": "Acme"},
 "facts": {"number": "B12K3M9Q2XA", "amount": 12345, "currency": "CNY", "due_at": 1800604800},
 "text": "my-cloud: bill B12K3M9Q2XA of Acme (org-7-k3m9q2xa) for 123.45 CNY was issued, due 2027-01-22."}
```

`kind` is `credits.low` (facts: `balance`, `currency`), `bill.issued` (`number`, `amount`,
`currency`, `due_at`) or `bill.overdue` (`number`, `amount`, `currency`); amounts are in minor
units (fen, cents). An organization's bills are its holder's, an account named `org-<id>-...`
with the organization's name for display. `username` and `display_name` are `null` once the
account is gone. `text` is a line for people, ready for a team chat: the receiver, an operations
system or a small relay, passes it on. Settings hold no secrets (`docs/plugins.md`), so a chat
robot whose URL carries its key (WeCom, DingTalk, Feishu, Slack) is reached through such a relay,
not named in `alert_url`. A post answered with anything but 2xx is tried again later, for up to 7
days; an alert may come twice (the same `id`). The plugin keeps no state.

To use it, build it and check what it exports:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2        # in plugin/, after step 6 below
gono-cloud plugin check target/wasm32-wasip2/release/my_cloud.wasm
```

Copy the `.wasm` next to the configuration (`plugins/my-cloud.wasm`), and uncomment `plugin`,
`plugin_sha256` (the SHA-256 that `plugin check` printed), `http_hosts`, `keys` and the settings
in `gono-cloud.toml`. `gono-cloud config check` shows the plugin, its hook and its host;
`gono-cloud plugin reload` (or SIGHUP) loads a new build without a restart. The plugin's tests run
natively (`cargo test`); the server's repository loads the built component with fake services in
`crates/server/plugins/tests/templates/`.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-cloud` in
   `gono-cloud.toml`, the folder `pages/my-cloud` and the links in its pages.
2. Keep the meters you sell and set their `unit`, `included` and prices. A meter left out is
   not charged.
3. Choose the top-ups: one `credits = true` plan per amount, priced in
   `[products.my-cloud.sale.prices.<currency>]`. The price is what the account's credits grow
   by. A monthly plan is optional.
4. Set the payment channels of the server (`[payments.*]`, `docs/deployment.md`). Mail (`[smtp]`)
   is needed for the notices of credits and bills.
5. Add the tables of `gono-cloud.toml` to the server's configuration and the pages to
   `[pages] dir`. `gono-cloud config check` shows the product and its meters.
6. To use the plugin, give it a `plugin/Cargo.toml` of its own, under your crate's name. The one
   here takes its version, edition, dependencies and lints from this repository's workspace,
   which a copy does not have; the SDK is not on crates.io and comes from the server's release:

   ```toml
   [package]
   name = "my-cloud"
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

   Change the alerts where your operations differ.

For every event of the product, not only the billing ones, the plugin of
[subscription-licence](../subscription-licence/) (T1) shows a webhook; its hooks combine with this
one's in one plugin.
