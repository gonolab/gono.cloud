# Template T3: a service membership

A server sells its own services: members use the web files, WebDAV and the Nextcloud apps, and a
higher tier adds S3 and relayed connections, with more storage. Buyers pay on the account pages
(or in the WeChat mini program), redeem activation codes and try it for free once; the services
open the moment the order is paid and close when the membership lapses. The engine does all of it
from the configuration; an optional plugin asks for an email address before a membership is
bought or tried.

```text
service-membership/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-plus/         # its public pages ([pages]): home, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
```

## How service grants work

- **A service** of the server (`files`, `webdav`, `s3`, `direct`, `relay`) is open for an account
  when an admin switched it on (the user page of the admin UI, `gono-cloud user services`) or an
  entitlement grants it. New accounts have every switch off, so a membership is what opens them.
- **What a membership grants** is the product's `services` and those of the tier whose time runs
  now. A trial grants them too. A higher tier's time runs first, so an upgrade adds its services
  at once and a lapsed upgrade falls back to the lower tier's.
- **Lapsing.** When the last stretch of time that grants a service ends, the service closes within
  half a minute, everywhere the server checks it: the web file UI, WebDAV, the Nextcloud apps and
  their app passwords, S3 keys, direct connections and the relay. An admin's switches stay as
  they are; a granted service never turns a switch on.
- **The files stay.** Closing the file services (`files`, `webdav`, `s3`) starts the account's
  grace period (`[quota] grace_days`) with the notices of an account over its quota; a cleanup may
  delete its files only after that. Renewing opens everything again.
- **Where it shows.** The account page marks each service an entitlement gives with its product
  and end ("Through My Plus membership until …"), the products tab lists them, the account API's
  entitlements carry `services`, and the mini program's `GET account` has `granted`.

`docs/deployment.md` ("Service grants") has the details.

## What the plugin adds

The plugin in `plugin/` is optional. Without it the template works as described above: any
account may buy or try the membership. With it, `may-buy` checks each purchase and trial first,
its rule off until its setting is set in `[products.my-plus.settings]`:

| Setting | What it does |
| --- | --- |
| `require_email` | An account without a verified email address can neither buy nor try the membership (`email-required`); the purchase page tells it, in its language, to add one on the account page. A lapsed membership's files stay closed for the grace period and may be cleaned up after it, and the notices that say so go by mail: an account that cannot get them should not store files it may lose. |

The plugin keeps no state: `accounts.get` says whether the account has an address, never the
address itself.

To use it, build it and check what it exports:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2        # in plugin/, after step 6 below
gono-cloud plugin check target/wasm32-wasip2/release/my_plus.wasm
```

Copy the `.wasm` next to the configuration (`plugins/my-plus.wasm`), and uncomment `plugin`,
`plugin_sha256` (the SHA-256 that `plugin check` printed) and the settings in `gono-cloud.toml`.
`gono-cloud config check` shows the plugin and its hook; `gono-cloud plugin reload` (or SIGHUP)
loads a new build without a restart. The plugin's tests run natively (`cargo test`); the server's
repository loads the built component with fake services in
`crates/server/plugins/tests/templates/`.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-plus` in
   `gono-cloud.toml`, the folder `pages/my-plus` and the links in its pages.
2. Choose the services: the ones every tier opens in the product's `services`, the ones only a
   higher tier opens in its own. A service the server does not run (`[s3]` or `[relay]` off;
   remote access runs only with the relay) opens nothing.
3. Set `[quota] default` to what an account without a membership may store, a `quota` for each
   tier, and `grace_days` to how long a lapsed account keeps its files.
4. Set the prices in `[products.my-plus.sale.prices.<currency>]` and the payment channels of the
   server (`[payments.*]`, `docs/deployment.md`). Mail (`[smtp]`) is needed for the notices.
5. Add the tables of `gono-cloud.toml` to the server's configuration and the pages to
   `[pages] dir`. `gono-cloud config check` shows the product; `gono-cloud user services <name>`
   shows an account's switches and what grants each service.
6. To use the plugin, give it a `plugin/Cargo.toml` of its own, under your crate's name. The one
   here takes its version, edition, dependencies and lints from this repository's workspace,
   which a copy does not have; the SDK is not on crates.io and comes from the server's release:

   ```toml
   [package]
   name = "my-plus"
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

   Change its rule where your product differs.

For more rules (a webhook of every event, a first-order bonus), the plugin of
[subscription-licence](../subscription-licence/) (T1) shows how; its hooks combine with this one's
in one plugin.
