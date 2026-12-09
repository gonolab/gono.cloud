# Template T2: a perpetual licence

An app sells a licence for good: one payment, with a year of updates, on a number of devices at
once. Buyers pay on the account pages (or in the WeChat mini program), redeem activation codes and
try the product for free once; holders renew the updates at a lower price whenever they want the
new releases. The engine does all of it from the configuration; an optional plugin adds months of
updates for renewing on time and during a launch.

```text
perpetual-licence/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-tool/         # its public pages ([pages]): home, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
```

## How a perpetual licence works

- **A perpetual plan** (`kind = "perpetual"`) gives its tier for good, with `updates_months` of
  updates. It has no `months` or `days`, and no trial: a free trial is a period plan of the same
  tier (`trial = true`), which ends like any period.
- **The first purchase** of a tier's perpetual plan makes the licence. The entitlement never
  lapses: the account keeps the tier, its seats and its features, and its devices keep their
  licences, after the update period ended.
- **Buying the plan again** while holding the licence renews the updates: the purchase page says
  "Renew updates", charges `sale.renewal_prices` (the list price again when the plan has none),
  and adds `updates_months` from the end of the current update period, or from now once it ended.
  No launch offer or kept price applies to a renewal; coupons do.
- **Upgrading to a higher tier.** An account holding the Standard licence sees the Pro licence as
  an upgrade on the purchase page, for the difference of the two plans' list prices now (¥398 −
  ¥198 = ¥200 here), never below 0; offers and coupons apply to the difference. The licence
  moves to Pro at once, and the update period starts again with Pro's 12 months: what was left
  of Standard's updates is not credited. A full refund of the upgrade gives the Standard licence
  back with its old update period. Bought as a plan instead, the Pro licence costs its full
  price, and Standard's update time waits behind Pro's.
- **No credit across kinds.** A licence gives no credit toward a subscription, and a
  subscription none toward a perpetual plan.
- **A subscription of a higher tier** beside the licence runs on top of it and falls back to the
  licence when it ends.
- **Refunds.** A full refund of the order that made the licence takes the licence back; refunding
  a renewal takes back only its update time.
- **Reminders.** 5 days before the update period ends the account gets "updates end soon" by mail:
  the updates end, the licence stays. Time of a lower tier that runs after the update period (a
  subscription beside the licence) is told of again 5 days before it ends, as the end of a
  subscription. Plugins hear `entitlement-ending` and `entitlement-lapsed` at the end of the time
  paid: the end of the update period (the updates end there, not the licence), or the end of
  that lower tier's time when it runs longer.

## In the app

The licence token (docs/account-api.md, "Licences") carries `perpetual: true` and
`updates_until`, the end of the update period, beside the tier and its features. The token still
expires after the server's `[licence] lifetime_days` and is renewed as usual, so a device that
signs out loses it; the update period does not shorten it.

The app compares its own release date with `updates_until`: a build released before then runs with
the licence's features, a later one asks the user to renew the updates (the Rust protocol crate's
`Licence::covers_release` does it). The release date is the app's, built in; the server never
sees it.

## What the plugin adds

The plugin in `plugin/` is optional. Without it the template works as described above: every
purchase of a perpetual plan gives exactly its `updates_months`. With it, `adjust-grant`
lengthens the update period that paid orders give (codes, trials and an admin's grants stay as
the plan says), each rule off until its setting is set in `[products.my-tool.settings]`:

| Setting | What it does |
| --- | --- |
| `early_renewal_months` | A holder that renews its licence's updates while they still run gets that many months more. Renewing after they ended, a first licence and an upgrade get none. |
| `launch_months`, `launch_until` | Every licence, renewal or upgrade paid before `launch_until` (RFC 3339, such as `2027-03-31T23:59:59+08:00`) gets that many months more. |

Both add up, and the audit log notes each grant they lengthened. The plugin keeps no state: the
account's entitlement tells whether a purchase renews the licence it holds: a perpetual licence
(`perpetual`) of the tier bought whose update time (`updates-until`) still runs. Time of a lower
tier never lengthens the update time, so a subscription beside the licence does not make a late
renewal an early one. The licence's tier is the entitlement's `licence-tier`, whatever tier
runs now: during a trial of Pro, a Standard holder that buys Standard renews early, and one that
buys Pro upgrades.

To use it, build it and check what it exports:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2        # in plugin/, after step 5 below
gono-cloud plugin check target/wasm32-wasip2/release/my_tool.wasm
```

Copy the `.wasm` next to the configuration (`plugins/my-tool.wasm`), and uncomment `plugin`,
`plugin_sha256` (the SHA-256 that `plugin check` printed) and the settings you want in
`gono-cloud.toml`. `gono-cloud config check` shows the plugin and its hook;
`gono-cloud plugin reload` (or SIGHUP) loads a new build without a restart. The plugin's tests
run natively (`cargo test`); the server's repository loads the built component with fake
services in `crates/server/plugins/tests/templates/`.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-tool` in
   `gono-cloud.toml`, the folder `pages/my-tool` and the links in its pages.
2. Choose the tiers (`rank`, `seats`, `features`) and a perpetual plan for each, with the months of
   updates it includes.
3. Set the prices in `[products.my-tool.sale.prices.<currency>]` and what holders pay for more
   updates in `[products.my-tool.sale.renewal_prices.<currency>]` (at most the list price), and
   the payment channels of the server (`[payments.*]`, `docs/deployment.md`). The server needs
   `[licence]` to sign the tokens.
4. Add the tables of `gono-cloud.toml` to the server's configuration and the pages to
   `[pages] dir`. `gono-cloud config check` shows the plans as "perpetual, 12 months of updates".
5. To use the plugin, give it a `plugin/Cargo.toml` of its own, under your crate's name. The one
   here takes its version, edition, dependencies and lints from this repository's workspace,
   which a copy does not have; the SDK is not on crates.io and comes from the server's release:

   ```toml
   [package]
   name = "my-tool"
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

   Change its rules where your product differs.

For fields of your own in the licence tokens or a webhook of every event, the plugin of
[subscription-licence](../subscription-licence/) (T1) shows how; its hooks combine with this one's
in one plugin.
