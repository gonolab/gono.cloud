# Changelog: Gono Cloud server

All notable changes to the Gono Cloud server (the `gono-cloud` binary and the crates under
`crates/server/`) are recorded here. Server releases are tagged `server-v<version>` (see
`docs/repository-layout.md`); the release workflow takes the release notes from this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The protocol stays backward
compatible within a major version: released clients keep working with newer servers.

## [Unreleased]

## [4.0.0] - 2026-12-09

A commerce engine with WebAssembly plugins: the server no longer knows products of its own.
Products, their tiers, plans, prices and sales come from `[products.<slug>]` in the
configuration; product plugins add rules and events (`docs/plugins.md`, WIT
`gono:commerce@1.0.0`); payment channels are plugins too, WeChat Pay and Alipay built in. With
them come upgrades, coupons and trials, auto-renewal, perpetual licences, storage quotas,
metered usage paid with credits or on monthly bills, organizations with seats, and six templates
to copy, each with a sample configuration, pages and an optional plugin (`templates/`).

Upgrading from 3.3.0 needs the configuration first (`docs/deployment.md`, "Upgrading from 3.x
to 4.0"): the built-in products are gone, so declare in `[products.<slug>]` every product whose
licences, entitlements, codes or orders the database holds; one that had licences, entitlements
or codes (Input Show) with `class = "licence-only"`, and with the plans its entitlements and
unredeemed codes name, 3.x's `month`, `quarter` and `year` of 1, 3 and 12 months. `serve`, the
commands that migrate the database and `gono-cloud config check --database` check this before
anything is migrated and name what is missing, and the install script runs the check before it
stops the old server. Migrations 8 to 102 then apply when the server starts, and a 3.x server
cannot start on the migrated database, nor with `[products]` in its configuration: **back up a
MySQL database with `mysqldump`, and the configuration, before upgrading**.

The built-in payment channels, WeChat Pay (with 委托代扣) and Alipay, are tested against
fixtures made with test keys only, not against the live channels: try each one with a real
merchant account (a small payment, its refund and, for 委托代扣, a signing and its cancellation)
before offering it to buyers.

### Added

- **Products from the configuration** (`[products.<slug>]`, `docs/deployment.md`, "Products"):
  each product the server knows has its name in English and Chinese, the site name of its
  pages, its class (remote, reached through the relay, or licence-only), the seats of its
  devices, the services its devices may offer and its plugin. A device of a product the
  configuration does not name is a remote device. `gono-cloud config check` lists the products.
- **The database is checked against the configuration before it is migrated**: `serve`, and
  the commands that would migrate the database, refuse a database that holds licences,
  entitlements, codes or orders of a product the configuration does not declare; one of 3.x
  also a product with licences, entitlements or codes declared other than licence-only, and
  plans its entitlements and unredeemed codes name that the product does not declare. A plan
  of 3.x declared with another length is a warning. `gono-cloud config check --database` runs
  the check alone and changes nothing; the install script runs it with the new release, as the
  service user, before it stops the old one.
- Tiers (`[products.<slug>.tiers.<id>]`), each with a rank, seats, a quota, services and
  features; a product without tiers has the one tier `default`. Plans
  (`[products.<slug>.plans.<id>]`) name their tier and run for a number of months or days, with
  names in English and Chinese. Grants, codes, `gono-cloud user entitlement --grant <plan>`,
  `gono-cloud codes create --plan <plan>`, the admin pages, the products tab and the mini
  program take the plans of the configuration. A code or a paid order whose plan the
  configuration no longer has waits for it.
- Licence tokens carry the tier of their plan and its features (`docs/account-api.md`, 5.1), and
  an entitlement of the account API its tier; the client's verifier has `Licence::has_feature`.
  `gono-protocol`'s `Entitlement.tier` is required, so a client built with this version reads
  the account API of 4.0 servers only.
- Prices of licence-only products (`[products.<slug>.sale]`): list prices for each plan sold, in
  one or more currencies, and a launch offer with lower prices between two dates. An account
  that pays a plan below its list price keeps that price for the plan and currency for good,
  after a lapse too.
- A paid order grants its plan and locks its offer price in one transaction; an order whose
  account was deleted while the payment was under way is kept as paid, for a refund.
- The purchase page of a product on sale, `/account/purchase/<product>`: the account's
  subscription, and each plan with what the account pays in the page's currency (`?currency=`,
  else the first a payment channel of the sale charges, else the sale's first), the list
  price struck through beside a lower price, and until when the subscription is paid if the plan
  is bought now. Without a payment channel the page says that payment is not open. Inside
  WeChat's own browser it asks the user to open it in their browser. The products
  tab links to it, and `gono-cloud config check` shows what is sold.
- `site_name` of a product names its site in the top bar and the title of its product pages and
  its purchase page, whose title is "Buy" and the product's name.
- `/account/redeem`, a short link to the redeem form on the products tab.
- `continue` on the consent page of a device's sign-in (`/login/v2/flow/<token>?continue=<path>`):
  once the user grants the device, the browser goes on to that page of the server, such as the
  purchase page. Only a local path is taken, and every detour of the sign-in keeps it.
- Renewal reminders: five days before a subscription to a product on sale ends, the products
  tab and the purchase page say so, and the account's address gets one message per end, in
  Chinese and English, with the link to the purchase page. `utc_offset` in
  `[products.<slug>.sale]` sets the time zone of the message.
- Product pages (`[pages]`): public pages of the products the server knows, such as
  `/products/<slug>` and `/products/<slug>/cancel`, written by the operator as Markdown files
  and read on every request. Raw HTML is shown as text and links go only to web, mail and local
  addresses. `_purchase.md` adds the operator's text to the purchase page, and `_footer.md` a
  footer below every page of the product and its purchase page.
- The purchase page shows its prices to visitors who are not signed in, with a button that
  signs in and comes back; the end of the launch offer is given in the sale's time zone
  (北京时间 in Chinese for UTC+08:00), and the offer note names the periods it covers.
- Migration 8: the table `price_locks`, `orders.offer` and `entitlements.reminded_until`.
- Migration 9: plans are IDs of the configuration rather than `month`, `quarter` and `year`;
  entitlements and their grants record the tier, and `price_locks` the currency.
- **Plugins** (`docs/plugins.md`): WebAssembly components of the WIT package
  `gono:commerce@1.0.0` (`wit/`), a world `payment` for payment channels and a world `product`
  for the hooks of a product, run by wasmtime in a sandbox: 5 seconds a call (30 with HTTP),
  64 MiB of memory, no files, sockets or environment; a call that traps fails alone. Their
  imports give them the log, the time, random bytes, HTTPS to the hosts the operator allowed,
  signatures and encryption with keys the server holds and they only name, a key-value store
  of their own, and for product plugins the product's accounts and entitlements. The SDK
  `gono-plugin-sdk` writes them in Rust. The engine calls product plugins (below) and pays
  orders through payment plugins, takes store receipts and renews automatically through them.
- Payment channels in the configuration (`[payments.<id>]`): the plugin (`builtin:<name>`, or
  a file pinned by `plugin_sha256`), its currencies, `http_hosts`, settings, key files and
  store product ids. `serve` loads them at start and `config check` lists them. The
  `channels` of a sale must be such channels, each charging one of the sale's currencies.
- `gono-cloud plugin check <file|builtin:name>` shows a component's world, version, exports,
  imports and SHA-256; `plugin test <plugin> <fixture>` calls it with recorded inputs and HTTP
  exchanges; `plugin reload` (or SIGHUP) makes the running server load the plugins again, all
  at once or not at all.
- The Cargo feature `plugins`, on by default, carries the WebAssembly runtime; building the
  server needs `rustup target add wasm32-wasip2` for the plugins it embeds.
- Migration 15: the table `plugin_store` (the plugins' key-value store).
- **Tiers on a time line** (`docs/account-api.md`, 3): an account's grants are laid out from
  now, the highest tier first and lower tiers resuming after it, so that buying a higher tier
  starts it at once and a lower one starts when the higher time ends. The entitlement of the
  account API names the plan and tier that run now, `tier_until` and `next_tier`; licence tokens
  end when the tier does.
- **Upgrades** to a plan of a higher tier, prorated by what was paid: the time left of a lower
  tier, paid in the same currency, is worth what it cost per day and is taken off the price;
  time that cost nothing moves to the new tier, shortened by the ratio of the tiers' prices.
- **Free trials**: a plan with `trial = true` is free once per account and product, started on
  the purchase page or in the mini program; reminders name a trial's end as such. A trial that
  needs automatic renewal (`trial_mandate`) starts with auto-renewal of the plan it
  `converts_to` (below); `config check` warns about one without `converts_to`.
- **Add-on seats** (`[products.<slug>.sale.seat_prices.<currency>]`, per tier, per seat and
  month): bought until the current tier ends, prorated to the day; licences count them.
- **Coupons**, named in the configuration (`[products.<slug>.coupons.<id>]`) or made in
  batches (`gono-cloud coupons create|list|show|disable|enable`, the admin UI's Coupons page):
  a percentage or an amount off the list price, limited by plans, currencies, dates and uses in
  all and per account. The buyer pays the lowest of the coupon, offer and kept prices, never
  two at once; a use is held while the order waits for payment.
- **Codes to give**: an order may buy up to 100 activation codes of a plan, which its page
  shows once it is paid.
- **One price quote for every purchase** (`gono_server_core::quotes`): the purchase page, the
  mini program and orders agree on what is paid, and an order records its list price, price,
  credit and coupon.
- **Refunds**: the admin UI's Sales tab lists every order and refunds one on its page, as
  `gono-cloud orders list|show|refund` does: in full (what the order gave is taken back;
  refunding an upgrade gives the lower tier's time back; an order whose time a later paid
  upgrade took over is refused, before the channel is asked), keeping the time, or shortening
  it in proportion. An order paid through a channel is refunded through it; "only record"
  (`--record-only`) records money given back some other way.
- The purchase page takes a coupon (`?coupon=`), offers the upgrades and the free trial, and
  says what an add-on seat costs. The products tab lists the account's orders, and
  `/account/orders/<id>` shows one with its refunds and the codes it bought to give.
- **What deleting an account ends**: the account page, the admin UI's deletion page and the
  mini program (`GET /gono/v1/wechat/account/deletion`) list the time paid and not used, the
  kept offer prices, the codes bought to give that nobody redeemed, and the orders kept for the
  books, and what refuses a deletion (an unpaid bill, an organization the account pays for).
- The mini program's buying API (`docs/wechat-miniprogram.md`, "Buying"): `prices`, `quote`,
  `trial`, `orders` and `orders/<id>`.
- **Paying through payment channels** (`docs/deployment.md`, "Payments"): the purchase page
  names the ways to pay and offers the currencies the sale's channels charge; each plan,
  upgrade, add-on seats and codes to give lead to a checkout page that says, above the pay
  button, what is bought, its price, until when it runs, the 30 minutes the order waits for its
  payment and where the refund rules are, with an unticked box to agree to the terms of sale
  that `terms_url` of `[products.<slug>.sale]` links. A payment is a single one unless the buyer
  chooses auto-renewal. The methods fit the client: QR codes (drawn by the server) and the
  channels' pages in browsers, `wx.requestPayment` in the mini program. An order that costs
  nothing is paid at once, without a channel.
- The order's page shows the QR code while the order waits, asks the channel at "I have paid"
  and when the buyer comes back from a channel's page, cancels the order at the channel too,
  and turns to "Paid" by itself.
- `/gono/v1/payments/<channel>/notify` takes the channels' notifications (any method, at most
  64 KiB) and answers what the plugin says. Each report is checked against its order (number,
  amount, currency, a transaction that paid no other order) and fulfils it once; the audit log
  records `order.paid`, `payment.mismatch` and `payment.duplicate`. A payment of an order that
  closed meanwhile still fulfils it.
- A watcher asks the channels about orders that have waited 2 minutes or more, backing off to
  every 30 minutes, closes them at the channel once their 30 minutes are over, and asks again
  about refunds the channels have not confirmed.
- Refunds through payment channels, under refund numbers of the server's, recorded when the
  channel confirms them (its answer, a notification or a check) and once only; a refund made in
  the channel's own console is recorded as reported. The admin UI's order page lists the
  refunds asked of the channel, with why one failed.
- The official payment channels `builtin:wechat-pay` (WeChat Pay API v3: Native QR codes, H5
  and JSAPI in the mini program; WeChat Pay public keys or platform certificates) and
  `builtin:alipay` (Alipay page and wap pay, RSA2 in public-key or certificate mode), with
  their settings and keys in `docs/plugins.md`, "Official channels", and fixtures made with
  test keys.
- The mini program pays (`docs/wechat-miniprogram.md`, "Buying"): `prices` lists the
  `methods`; `POST products/<product>/orders` places an order and answers the parameters of
  `wx.requestPayment`; `orders/<id>/pay`, `check` and `cancel`. Orders carry their `number`,
  `pay_method` and `expires_at`.
- `gono_plugin_sdk::time` formats and reads RFC 3339 and plain times at an offset, and
  `form::encode_value` encodes one value of a form.
- `[billing] retention_years` (10 by default, 1 to 30): how long the orders of deleted
  accounts, with their refunds and coupon uses, and their credits ledgers and bills are kept
  after their last change, without the account; `gono-cloud config check` shows `[billing]`
  and the meters.
- Migration 20: `entitlement_periods`, `trials_used`, `coupons`, `coupon_uses` and `refunds`;
  orders gain their kind, quantity, prices, credit, coupon and end; grants their length and
  what revoked or shortened them; entitlements their add-on seats; codes bought to give their
  order and buyer.
- Migration 25: orders gain their number (`G` and the id for orders placed before), when they
  close, the method they are paid with, the QR code's payload and their checks; the table
  `payment_refunds`.
- **Product plugins** (`[products.<slug>] plugin`, `docs/plugins.md`): a component pinned by
  `plugin_sha256`, with `allow_grant`, `http_hosts`, `keys` and `settings` as payment channels
  have them. `serve` loads them with the payment channels and refuses to start when one does
  not load; `plugin reload` loads changed ones; `config check` lists their exports and hosts.
- The engine asks a product's plugin: `may-buy` before an order and before a free trial (the
  buyer reads its refusal), `adjust-grant` before every grant (admin, CLI, code, order, trial,
  the plugin's own) for the time, the seats and a note in the audit log, `licence-claims` for
  fields of its own in licence tokens (`Licence::claims` of `gono-protocol`; the engine's
  fields cannot be overridden), `redeem` for codes of the engine and `redeem-foreign` for codes
  of its own. A refused code is `403 code_refused` on the account API and in the mini program,
  and a message on the products tab; a refused trial `403 refused` in the mini program.
- The plugin's `commerce` import reads the product's entitlements and orders and, with
  `allow_grant`, grants, sets seats and revokes paid orders, recorded with the actor `plugin`;
  `accounts` reads an account's name, age, language and whether it has an email address.
- **Pages and endpoints of product plugins**: `/products/<slug>/x/<path>` (pages in the site's
  layout, rendered by the server from the plugin's blocks: Markdown as `[pages]` renders it,
  links, forms behind the CSRF check, QR codes, notices, tables, prices, polling) and
  `/gono/v1/products/<slug>/x/<path>` (JSON for the product's apps, as their device or as
  nobody). Plugins never see cookies or credentials.
- **Product events**: paid and refunded orders, grants, ends coming and passed, devices joining
  and leaving, and accounts being deleted are queued in the transaction of the change for the
  product whose plugin takes events, and delivered in order per account, at least once, with
  backoff up to a day; after 7 days an event is dead. The admin UI's new **Plugins** page lists
  the plugins, the waiting and dead events (to try again or drop, in the audit log) and the
  periodic jobs.
- **Leases of periodic jobs**: the cleanup pass, reminders, the ends of entitlements, event
  delivery and the payment checks run on one instance at a time when several share a
  database.
- Checkout asks the product's plugin first (`may-buy`); the purchase page shows its refusal,
  and the mini program answers `403 refused` with its reason and message. Plugins and events
  name an order by its id, and show its number to people.
- **Template T1** (`templates/subscription-licence`): a subscription licence to copy, with a
  product plugin (token fields by tier, a limit on paying ahead, a first-order bonus, a signed
  webhook, a licence page and a status endpoint), a sample configuration and sample pages.
  It is built and tested with the server.
- Migration 30: `event_listeners`, `plugin_events` and `job_leases`; entitlements note the ends
  told to plugins.
- **Storage quotas** (`[quota]`, `docs/deployment.md`, "Quotas"): one quota per account for the
  web file UI, WebDAV, the Nextcloud apps, S3 objects and unfinished uploads. It is the largest
  `quota` of the tiers the account runs or `[quota] default`, unless an admin gave the account
  its own (the admin UI, `gono-cloud quota set`). Writes that do not fit are refused before
  their data is kept: `507` for WebDAV and the Nextcloud apps, `403 QuotaExceeded` for S3, a
  message in the web file UI. Reads, moves and deletes always work. WebDAV reports
  `quota-used-bytes` and `quota-available-bytes`, the Nextcloud apps their quota.
- **Grace periods**: an account over its quota (after a lapse or a smaller tier), or storing
  files after the file services a plan gave it lapsed, is read-only for `[quota] grace_days`
  (365) and told by mail when it starts, after 30 and 90 days, monthly, and 30, 7 and 1 days
  before it ends. The account page, the admin UI (with an "Over quota" list), the account API
  (`storage`) and the mini program (`storage` in `GET account`) show what the account stores,
  its quota and its grace period.
- `gono-cloud quota show|set|recount|cleanup`. `cleanup` lists what accounts past their grace
  period store beyond their quota, unfinished uploads first, then their oldest files, and
  deletes it only with `--yes`, audited as `quota.cleaned` and told by mail; nothing deletes
  on its own. `recount` rebuilds what accounts store; `rescan` corrects it too.
- **Template T4** (`templates/storage-plans`): storage plans to copy, tiers of 50 GB, 200 GB
  and 1 TB with monthly and yearly plans.
- Migration 35: `storage_usage` (what each account stores, its own quota and its grace period)
  and the bytes of unfinished Nextcloud uploads.
- **Auto-renewal** (`docs/deployment.md`, "Auto-renewal"): where a channel of the sale signs
  mandates, the checkout page of a plan offers it below the one-time payment, with what is
  charged now and each period after, the next charge's date, the channel, the consent a higher
  price needs, how to cancel and the refund rules, and an unticked box to agree. The first
  period is paid while signing. The purchase page's ways to buy name it, and its panel shows
  the auto-renewal with "Cancel auto-renewal" and, while a higher price waits, "Accept the new
  price". A trial with `trial_mandate = true` starts when its auto-renewal is signed and ends
  when it is cancelled during the trial.
- The renewal job (the lease `mandates`): three days before the time paid ends it places the
  next period's order at what the account pays then, gives the channel's pre-debit notice, and
  charges from a day before the end; a failed charge is tried again after 6 hours, then twice
  as long, and auto-renewal ends after 4 failures. A higher price waits for the account's
  consent and otherwise ends auto-renewal with the time paid; a plan no longer sold ends it.
  Mails tell of a price to accept, a failed charge and the end; the renewal reminder says what
  is charged, when and through which channel.
- Cancelling auto-renewal on the purchase page, in the mini program, at the channel (reported
  by it) and by deleting the account, which lists it among what the deletion ends. The
  channel is asked to cancel until it confirms. Product plugins hear `mandate-created`,
  `mandate-cancelled` and `mandate-charge-failed`.
- The mini program's auto-renewal (`docs/wechat-miniprogram.md`, "Auto-renewal"):
  `GET` and `POST products/<product>/renewal`, `renewal/check`, `renewal/cancel` and
  `renewal/accept`; the deletion review's `auto_renewal` ending.
- **WeChat Pay's 委托代扣** in `builtin:wechat-pay` with `[payments.<id>.settings.papay]` and
  the API v2 key `api-v2`: signing while paying (QR code, H5, `wx.requestPayment`) or alone (a
  trial: WeChat's signing mini program or page), the pre-debit notice, charges, contract
  queries, cancelling and API v2 notifications, tested with fixtures made with test keys.
- **Store channels** (`docs/deployment.md`, "Store channels"): `[payments.<id>.skus]` maps a
  store's product IDs to plans; devices (app password) and the mini program (session) send
  receipts to `POST /gono/v1/payments/<channel>/receipts`, which the channel's plugin verifies;
  each purchase is granted once as a paid order at the store's amount, a store's renewal goes
  to the account whose receipt started it, and a revoked purchase is refunded in full.
- The payment world's `wechat` import, for channels with `wechat = true`: the mini program's
  access token and signatures with the session key of the account's latest sign-in in the
  mini program, kept sealed only while such a channel is configured.
- The `crypto` import's `keyed-digest` (MD5 or HMAC-SHA256 of data followed by a key the
  plugin never sees), and the `mandates` export's `mandate-notice` and `mandate-query`.
- `crates/plugins/example-store`: an example store channel with fixtures, and a walk-through in
  `docs/plugins.md`, "Store channels".
- Migration 40: `payment_mandates` and `payment_receipts`; orders note the mandate that pays
  them.
- **Perpetual licences** (`docs/deployment.md`, "Perpetual licences"): a plan of
  `kind = "perpetual"` with `updates_months` sells its tier for good with months of updates. The
  entitlement never lapses; its tokens carry `perpetual` and `updates_until` and expire with the
  token lifetime only, and the client's verifier has `Licence::covers_release`. Buying the plan
  again renews the updates at `[products.<slug>.sale.renewal_prices]` (shown as "Renew
  updates"), auto-renewal too; the update reminder mail says the updates end, before the update
  period ends (a subscription of a lower tier after it is reminded of in its turn). Time of the
  licence's tier or a higher one is update time; a subscription of a lower tier is not and runs
  after the update period (`updates_until` may be before `paid_until`), and auto-renewal of the
  perpetual plan renews when the updates end. A full refund of the order that made the licence
  takes it back. The purchase page, the products tab, the admin
  UI, the CLI, the account API (`perpetual`, `updates_until`) and the mini program (`perpetual`
  and `renewal` in quotes) show it.
- **Perpetual upgrades** (`docs/deployment.md`, "Upgrading a perpetual licence"): the holder of
  a licence of a lower tier buys a higher tier's perpetual plan as an upgrade for the difference
  of the two plans' list prices in the page's currency, never below 0; offers and coupons apply
  to the difference, and it keeps no price. The licence moves to the higher tier at once and the
  update period starts again with the higher plan's (the lower update time is cut, not
  credited); a full refund of the upgrade gives the lower licence back with its old update
  period, and the lower orders are refunded only after it. A licence gives no credit toward a
  subscription (renewals of the updates included), and a subscription none toward a perpetual
  plan (the quote's refusal `perpetual`). The purchase page lists such upgrades with what the
  licence takes off, the checkout shows the higher plan's price and the licence's (and, for any
  perpetual plan, that the licence stays, with when its updates end), and the mini
  program's quotes carry `licence_list`, `replaces` and `updates_until`.
- **Service grants** (`docs/deployment.md`, "Service grants"): the `services` of a product and
  of its tiers open those services of the server while the entitlement's time runs, beside the
  admin's switches. Every check reads one expression (the web file UI, WebDAV and the Nextcloud
  apps, app passwords, S3 keys and public buckets, device sign-in, direct connections, the
  relay, the account page and the mini program); a lapse closes them within 30 seconds (the job
  of the lease `service-grants`), the file services with the grace period of quotas. The
  account page and the admin UI say which entitlement grants a service and until when,
  `gono-cloud user services` prints it, the account API's entitlements carry `services` and the
  mini program's `GET account` has `granted`.
- **Template T2** (`templates/perpetual-licence`): perpetual licences of two tiers with 12
  months of updates and renewal prices. **Template T3** (`templates/service-membership`): a
  membership that opens the file services, and S3 and the relay in its higher tier, with
  storage quotas.
- **Metered usage** (`[products.<slug>.meters.<meter>]`, `docs/deployment.md`, "Metered
  usage"): bytes relayed at the full rate, bytes downloaded (WebDAV, the web file UI, direct
  links, S3), storage sampled hourly in GB-days, and requests (WebDAV, direct links, the API of
  the Nextcloud apps, the web file UI and S3) are counted per account by every instance,
  written every minute and charged by the hour at the prices of the product that meters them,
  with an allowance each month while a plan of it runs. Fractions of a minor unit carry over.
  An hour is charged to whoever pays for the account's usage when it is charged (a member who
  joins or leaves a postpaid organization may move about an hour to the other side), and
  storage is sampled only while its usage is paid for.
- **Several products with meters**: each meters the usage of the services it grants and
  is paid for on its own, with a billing account (currency, credits, postpaid terms, cap), a
  ledger and monthly bills per account and product; an overdue bill takes only its product's
  services to their free tier. `config check` refuses two products with meters that grant the
  same service, more than one that meters storage, and a meter that counts none of its
  product's services. The billing tab (`?product=`), the admin UI (a panel per product, each
  with its own last 48 hours of usage), the mini program (`?product=`, `products`, the
  organization's `accounts`), the mails (in the subject, and a first line of the text) and
  `gono-cloud org billing --product` name the product; `gono-cloud user billing` lists an
  account's billing accounts across the products.
- Storage is priced in GB-days: `unit` and `included` of `storage_gb_days` are sizes stored for
  days (`"1 GB-day"`, `"300 GB-days"`, an allowance a month like the other meters), and the
  bills and the billing tab show GB-days.
- **Prepaid credits**: plans with `credits = true` are top-ups that add their list price to the
  account's credits of the product, in one currency per account and product. They name no
  `tier`, even in a product with tiers, and are not granted as time: the admin UI and
  `gono-cloud user entitlement --grant` do not offer them, and a batch of codes refuses them. While they last,
  the account may use the metered product's `services` without an admin's switch. Usage spends
  them; when they run low the account is told once (`credits.low`, a mail), and once spent its
  metered services fall to their free tier (direct connections with the relay's limited rate;
  the file services closed with the grace period of storage quotas, reason `unfunded`) until a
  top-up. Refunding a top-up takes its credits back.
- **Postpaid bills**: an admin lets an account pay afterwards, with an optional cap a month,
  which grants the metered services like credits. Its usage goes on a monthly bill, issued when
  the month ends (`bill.issued`, a mail), reminded a day before it is due and overdue
  `[billing] due_days` (7) later (`bill.overdue`), when the product's metered services fall to
  their free tier, until it is paid, for the accounts whose usage that billing account pays: the
  account itself, or a postpaid organization's members; what entitlements, seats, other
  products and an admin's switches grant stays. A month whose bill reached the cap leaves the
  account at its free tier until the next month, which lifts it. Bills are paid as orders
  through the payment channels. An unpaid bill stops the account's deletion; deleting it
  forfeits its credits.
- The billing tab of the account page (`/account/billing`): credits or postpaid terms, this
  month's usage and prices by meter, bills with their pages and payment, and the ledger. The
  purchase page lists the top-ups with the plans. The mini program has `GET billing`,
  `GET bills/<number>` and `POST bills/<number>/pay`, and `blocking` in `GET account/deletion`.
- The admin UI's user page shows the account's metered usage by month and hour, its bills and
  ledger, and sets its currency, adjusts its credits and sets its postpaid terms, audited
  (`credits.currency`, `credits.adjusted`, `credits.postpaid`) with the admin's name and
  address.
- Plugin events `credits-low`, `bill-issued` and `bill-overdue` (WIT `gono:commerce` product
  world); template T1 forwards them.
- **Template T5** (`templates/metered-usage`): a metered product to copy, with a monthly plan
  that includes an allowance, top-ups of credits and prices for the four meters, and how to
  split the file services and the relay into two products with meters.
- Migration 45: `usage_counters`, `billing_accounts`, `credit_entries`, `bills`,
  `usage_charges` and `metered_services`, and the grace reason `unfunded` of `storage_usage`
  (the table is built again).
- Migration 50: `entitlement_grants.perpetual`, `entitlements.perpetual_tier`,
  `perpetual_plan` and `services_at`, and the table `service_grants`.
- **Auto-renewals in the admin UI and the CLI** (`docs/deployment.md`, "Auto-renewal"): an
  account's page lists its mandates (product and plan, channel, price and a higher one waiting
  for consent, state, next charge, history and the orders they paid), and an admin cancels a
  live one, at its channel too; `gono-cloud mandates list`, `show` and `cancel` do the same. The
  end reason is `admin`, the account is told, and the audit log names the admin or the CLI.
- **Mini program messages of auto-renewal** (`docs/wechat-miniprogram.md`, "Subscription
  messages"): `renewal_reminder`, `renewal_charged`, `renewal_failed`, `renewal_price`,
  `renewal_ended` and `renewal_changed` templates in `[wechat.templates]`, sent beside the mails to a WeChat that
  accepted them and opening the product's page. The renewal reminder runs without `[smtp]` when
  those templates are set.
- Perpetual plans have their own date: the purchase page's column says "Updates until, if
  bought now" (or a note beside a perpetual plan among others), and the mini program's quotes
  of a perpetual plan carry `updates_until`.
- `export_product!(Plugin, hooks: [...])` of the plugin SDK, and the optional `hooks` export of
  the `product` world: a plugin names the hooks it implements, and the server calls only
  those and queues events only for one that implements `on-event`; a name that is no hook of
  the server refuses the plugin. `gono-cloud plugin check`
  prints the hooks. Plugins without the export load as before.
- **Organizations** (`docs/deployment.md`, "Organizations"): an organization has a name, one
  payer and members who accepted an invitation (a code or a link, for one person, valid 7
  days). Members may leave, the payer may remove them or hand the organization to another
  member, and an admin may change its payer. Members share no files and have no roles beyond
  the payer. What an organization buys belongs to a hidden, disabled holder account, so its
  orders, entitlements, billing account and bills work as any account's; the payer sees and
  pays them, and mails about them go to the payer.
- **Seats** (`[products.<slug>] organizations = true`, `member_devices`): the payer buys plans,
  upgrades and add-on seats of such products for the organization (one-time payments) and
  assigns their seats to members. A member with a seat holds the product as if the
  entitlement were its own: licence tokens for `member_devices` devices, the tier's services
  and quota. Its own entitlement of the product counts instead when it is better. Leaving or
  losing the seat keeps the tokens its devices hold until they expire, and the seat goes back
  to the organization; seats beyond what the organization holds are taken back, latest first.
- **Organization bills**: an admin may make an organization postpaid, with one currency and an
  optional cap a month. Its members' metered usage goes on its bill, the payer pays it, and
  while one is overdue the members' metered services fall to their free tier.
- An account that pays for an organization is not deleted (`pays_for_organization`) until it
  hands the organization over or dissolves it; a member's deletion makes it leave. Dissolving
  deletes the holder, whose orders and bills stay without the account for the books.
- The account page's **Organization** tab: a member sees its organization and seats and
  leaves; the payer invites, removes members, assigns and frees seats, buys for the
  organization, sees its bills and orders, renames it, hands it over or dissolves it. Joining
  takes the code of an invitation or its link.
- The admin UI's **Organizations** page creates organizations, changes their payer, removes
  members, assigns seats and dissolves them; `gono-cloud org list`, `show`, `create`,
  `rename`, `set-payer`, `remove`, `assign`, `unassign`, `billing` and `dissolve` do the same.
  Every change is audited (`organization.*`).
- The account API's and the mini program's entitlements name the organization a seat comes
  from (`organization`). The mini program gets `GET organization`, `organization/join`,
  `leave`, `invitations`, `invitations/<id>/withdraw`, `members/<id>/remove`, `seats` and
  `seats/remove`, buys for the organization with `organization` on `prices`, `quote` and
  `orders`, and lets the payer read and pay the organization's orders and bills.
- **Template T6** (`templates/team-seats`): a team product to copy, sold to organizations with
  add-on seats.
- **Seat history** (`docs/deployment.md`, "Organizations"): who held which seat of which
  organization and product, of which tier, from when to when, and why it ended (taken back,
  left, removed, reduced, lapsed or dissolved), kept after the organization is dissolved. The
  Organization tab shows the payer the organization's and every account its own, also of
  organizations it left; the admin UI's organization page, `gono-cloud org show` and the new
  `gono-cloud org history <username>` print it, and the mini program's `GET organization` has
  `seat_history` and, for the payer, `history`.
- The file services a seat gave start the member's grace period of storage when the seat ends
  (reason "service", with its notices), as those of a plan of its own do; a seat given again,
  its own tier or an admin's switch ends it. The member is told by mail when its seat was
  taken back, it was removed, the organization has fewer seats, its entitlement lapsed or it
  was dissolved.
- Plugin events `member-joined`, `member-left`, `seat-assigned` and `seat-removed` in
  `gono:commerce@1.0.0` (`docs/plugins.md`, "Events"), with the organization's id and name, the
  product and tier of a seat, and the reason, to the plugin of the seat's product or of every
  product the organization holds; template T1 posts them to its webhook.
- **Sample plugins of templates T2 to T6** (`templates/*/plugin`, `docs/plugins.md`,
  "Templates"), optional, built and tested with the repository as T1's is: T2 adds months of
  updates for renewing a licence's tier while its update time runs and during a launch
  (`adjust-grant`); T3 asks for an email address before a membership is bought or tried
  (`may-buy`); T4 sells a smaller storage tier only in the last days of a larger one's time
  (`may-buy`, with the tiers' sizes in its settings); T5 posts signed alerts of low credits and of
  bills for the operator (`on-event`); T6 may sell to organizations only (`may-buy`,
  `organizations_only`), names the organization in the tokens of members with a seat
  (`licence-claims`, from the organization the server tells it) and posts a signed directory of
  members and seats for the app's server (`on-event`). Each README says what its template does
  without it.
- Migration 55: `organizations`, `organization_members`, `organization_invitations` and
  `organization_seats`.
- Migration 60: the six renewal messages in `mp_subscriptions` and `mp_messages`.
- Migration 75: `organization_seat_history`, opened for every seat assigned when it runs.
- Migration 80: the books of metered usage name their product (`usage_counters`,
  `billing_accounts`, `credit_entries`, `bills`, `usage_charges`, and `metered_services` per
  product and service).
- **Automatic payment of bills** (`docs/deployment.md`, "Automatic payment of bills"): an
  account postpaid for a product with meters, or an organization's payer for the organization,
  signs a mandate of that product's bills (one for each product with meters) on the product's
  Billing tab (or the Organization tab) or in the mini program (`billing/autopay`, with
  `product`), with its own consent text and a cap per bill (the product's postpaid cap or
  lower), through a channel of the product's sale that charges varying amounts; channels that
  cannot are not offered. A bill of the product issued while it is active and not above the
  cap is charged by the renewal job: the mail of the issued bill says so, and
  its page and the mini program take no payment meanwhile (`409 collecting`); a bill whose
  collection did not start (an error) is taken up by the metering job's next pass. A refused or
  failed charge is not tried again: the bill is left to its page and the overdue rules, with a
  mail; two bills in a row that could not be charged end it, with a mail. A bill being charged
  does not turn overdue. Cancelling, ends at the channel, the deletion page (`automatic_bills`,
  with its `product`), the admin UI and `gono-cloud mandates` work as for auto-renewal; a bill
  whose charge had not started goes back to its page, and one whose charge the channel took up
  waits for the channel's answer. The mini program's `billing/autopay` takes `agree` (`409
  agree` without it), as the Billing tab's box; so does its `products/<product>/renewal`, as
  the checkout's box of auto-renewal.
- **Organizations renew and try** (`docs/deployment.md`, "Auto-renewal" and "Organizations"):
  the payer signs auto-renewal of an organization's plan on the Organization tab's checkout or
  in the mini program (`organization` on `renewal`). Each period's price includes the add-on
  seats the organization holds then and the charge renews them with the plan (a refund gives
  them their end back); a higher price waits for the payer's consent, and reminders, mails and
  mini program messages go to the payer. Handing the organization over ends its mandates
  (`payer_changed`, at the channel too) and mails the payer before: the new payer signs again.
  A plan with `trial = true` is tried once per organization and product (`organization` on
  `trial`), with `trial_mandate` as for accounts; template T6 has one. Add-on seats bought or
  refunded while a renewal waits for its charge replace its order at the new price (consent
  first when it is higher). Members of a postpaid organization who leave or are removed, or
  whose organization is dissolved or no longer postpaid, start the grace period of storage for
  the files its metering opened.
- WIT `gono:commerce@1.0.0`: `mandate-kind` (`renewal`, `bills`) as `mandate.kind`, and
  `support.bills`. WeChat Pay's `papay` takes `bills_plan_id`, a 委托代扣 template of
  non-fixed amounts, for mandates of bills.
- Migration 85: `payment_mandates.kind`, `orders.seats` (the add-on seats a renewal renews),
  `bills.mandate_id` and `bills.collection`.
- **Auto-renewal follows an upgrade** (`docs/deployment.md`, "Auto-renewal"): an upgrade paid
  while auto-renewal renews a plan of a lower tier, of an account or an organization, perpetual
  licences included, moves it to the upgrade's plan. At a price not above the one agreed to it
  renews at that price, with a mail and the mini program's `renewal_changed`; a higher one
  waits for consent (mail, mini program message, "Accept the new price"; for a perpetual licence until its update period ends); a plan
  not sold in its currency ends it. A renewal waiting for its charge is closed, unless the
  channel already took the charge up. A full refund of the upgrade moves it back to the plan and
  price before, with a mail and `renewal_changed`; two upgrades are refunded latest first, each moving it back a step.
  Audited as `mandate.plan_changed`.
- Migration 86: `payment_mandates.upgrade_order_id`, `plan_before` and `price_before`.
- Migration 100: `mandate_upgrades`, the plan and price before each upgrade that moved a
  mandate, in place of the columns of migration 86.
- Migration 101: `orders.paid_at`; refunds of add-on seats look at the orders paid after them.
- Migration 102: `postpaid_membership_ends`, when a postpaid organization stopped paying a
  member's metered usage.
- Mails about an organization's auto-renewal link to the Organization tab.
- **Product plugins learn more** (`gono:commerce@1.0.0`, `docs/plugins.md`): a purchase names
  its plan's tier and, for an organization's holder, the organization (id and name), and so does
  `accounts.get`; `accounts.get-storage` tells what an account stores, its quota and where it
  comes from, whether it is read-only and its grace period; an entitlement tells the tier that
  follows the current one and when (`next-tier`, `tier-until`), a trial, a perpetual licence,
  its update time (`updates-until`) and its own tier (`licence-tier`). The example product
  shows them; template T2 takes a holder that renews its licence during a trial of a higher tier
  for renewing early.
- Plugin hook **`top-up-bonus`**: the plugin of a product with meters may add credits to a paid
  top-up, up to the credits bought, in the top-up's ledger entry with its note; audited as
  `credits.bonus`. A refund of the top-up takes the bonus back with the credits, in proportion
  for part of the price.
- **The WIT is complete and frozen** (`gono:commerce@1.0.0`, `docs/plugins.md`, "Versions"):
  purchases, grants, `order-paid` and `commerce.order` say what an order buys (`order-kind`:
  `plan`, `upgrade`, `seats`, `codes`, `credits`, `bill`) and how many (`quantity`);
  `commerce.order` tells what its refunds gave back (`refunded`) and when it was paid
  (`paid-at`); `licence-claims` is told the entitlement the token licenses, an organization's
  through a seat with the organization (`licence`); a `store-purchase` may name the account
  the store's data names (`account`), which the server uses for a notification of a
  subscription that no receipt named an account for; a `mandate` has its `period`; the payer's
  openid is `payer.platform-id`; `hooks.implemented` lists hook names; events the WIT has no
  case for, and clients, order kinds and grant sources of later servers, come as `other`; the
  grant source `store`, which no grant had, is gone. Later servers add interfaces and
  functions, `other` cases and keys of `extra` only.
- **The WIT is open for later servers** (`docs/plugins.md`, "Versions"): every variant a later
  server may grow ends in `other(extension)` (a name and JSON facts), and records likely to
  grow end in `extra`, a JSON object both sides read the keys they know of; each type says what
  the other side does with an `other` it does not know, and the types left closed say why. The
  client `mini-program` is `wechat-mini-program`. A component built for a later minor version
  is refused for its version before anything else, and the host's tests load components built
  for `1.0.0`.
- Payment plugins (`gono:commerce@1.0.0`): `methods` gets the client, language, currency,
  amount and purpose; actions add `post-form` (an HTTPS form the page posts at once, let
  through by its `form-action`) and `instructions` (text such as a bank transfer's, shown after
  checkout and when the order is opened to pay); reports add `action-needed` (SCA), disputes
  (`dispute-opened` and `dispute-won` audited and logged for the admin, `dispute-lost` a full
  refund with the origin `dispute`), and the channel's `fee` and `tax` (audited as
  `payment.fees`); an order says what it buys, how many and for which organization; an error's
  `failure` says whether trying again may help and when (`retry-after`), and a charge or notice
  of auto-renewal that fails for good fails at once while a transient one waits as asked; a
  mandate has an `anchor`, `mandate-create` gets the chosen method, and `suspended` is
  reported; `receipt` gets the request's language; `http.send-with-secrets` puts secrets of
  the configuration's keys into headers the plugin never reads.
- **Store purchases** say how many units (the grant is that many times the plan), whether
  family-shared (granted, booked at 0), of the store's sandbox (taken with `[payments.<id>]
  sandbox = true` only, otherwise the receipt outcome `unsupported`), revoked with when, why and
  how much of a partial refund (a partial one is audited as `store.partial_refund` and leaves
  the grant), or reinstated (granted again); and the grace period's end, the store's
  auto-renewal status and offer.
- Product plugins: a purchase names the person who buys for an organization (`acting`), whether
  it signs auto-renewal, its coupon and the page's language; `redeem` and `redeem-foreign` get
  the language (`foreign-code`), and `redeem-foreign`'s grant may set the time, seats and note
  as `adjust-grant` may; `commerce.grant` is idempotent by its reference; `order-refunded` says
  the refund's id, its effect and its origin. A page's answer or block of a later server is an
  error page or left out, and logged.
- A product plugin's `commerce.grant` refuses a credits plan (`invalid`), and its `revoke` of
  an upgrade tells the account that its auto-renewal moved back, by mail and the mini program's
  `renewal_changed`, as an admin's refund does.
- The plugin store holds 100 000 keys per plugin that have not expired, up from 10 000;
  `docs/plugins.md` says to give marks of handled events an expiry.

### Changed

- Deleting an account no longer keeps its orders under its ID: they, their refunds and coupon
  uses lose the account at once (a random negative ID) and stay for `[billing]
  retention_years` instead of three years.
- The server knows no products of its own: their names, classes, seats and plans come from
  `[products.<slug>]`.
- The usage of the web file UI and of WebDAV and the Nextcloud apps is read from
  `storage_usage` instead of summing the account's files on every request.
- The services an account may use are its switches **or** what it is granted (an entitlement's
  services or funded metered usage), read by every check through one expression; an admin's
  switch always holds. The admin UI and `gono-cloud user services` show and change the switches
  alone; the account page, the account API and the mini program show the services the account
  may use now.
- The systemd unit no longer sets `MemoryDenyWriteExecute=yes`: plugins, the built-in payment
  channels too, are compiled to executable memory, which it forbids. The install script
  replaces the unit; a drop-in of your own in `/etc/systemd/system/gono-cloud.service.d` must
  not set it again. A plugin that cannot load for that reason says a sandbox forbids
  executable memory, instead of calling the plugin invalid.

## [3.3.0] - 2026-12-07

Signing in with a code mailed to the account's email address, and signing up with one; and
Gono Cloud on MySQL 8 again, which 3.2.0 and 3.2.1 could not set up or upgrade. Migration 7
applies when the server starts, and a 3.2.x server cannot start on the migrated database:
**back up a MySQL database with `mysqldump` before upgrading**.

### Added

- **Signing in with an email code** (`docs/deployment.md`, "Signing in with an email code").
  With `[sign_in] email_code = true` (it needs `[smtp]`), the sign-in page of the file UI and
  the consent page of a device that signs in offer "Sign in with an email code" at
  `/login/code`: a 6-digit code mailed to the address signs in to the account that has it, with
  its second step if two-step verification is on, and confirms the session as a fresh Google or
  WeChat sign-in does. Every address gets the same answer. Codes are bound to the browser that
  asked by a cookie (`gono_code`), valid for 10 minutes and 5 tries, and limited per address,
  client network and server; sign-ins are audited as `signed_in` with `method: "email_code"`
  and the client's address only.
- **Signing up with an email code.** With `[sign_in] email_signup = true` as well, an address
  no account has leads from its code to the sign-up form (a generated `em…` username, a
  display name and the terms), and the account gets the address and no password
  (`created_via = 'email'`, "Self-service: email code" in the admin UI). Sign-ups share the
  daily caps of the other sign-ups.
- **Migration 7.** The database gains `sign_in_codes`, and `users.created_via` admits
  `email`, `phone`, `huawei` and `apple`. On SQLite the `users` table is rebuilt in place
  (keeping every row and what refers to it); on MySQL 8.0.16 and later its CHECK constraint is
  replaced.

### Changed

- **An email address is a way in.** An account that has an address but no password may unbind
  its last identity, and the account page refuses to remove the address of an account that has
  neither a password nor an identity.
- **A sign-up goes on to the page it started from.** An account created by signing up with
  Google, GitHub or WeChat on a device's consent page comes back to that page, as its sign-in
  would, instead of the account overview.

### Fixed

- **MySQL 8.0.16 and later.** Migration 6 of 3.2.0 failed there ("Column 'redeemed_by' cannot
  be used in a check constraint", error 3823), so that 3.2.0 and 3.2.1 could neither set up a
  database on MySQL 8 nor upgrade one, and left the upgraded database recorded as "partially
  applied". The migration no longer has that CHECK (MySQL 5.7 never enforced it; SQLite keeps
  it). A database that applied it as released (MySQL 5.7) gets its new checksum recorded, and
  one where it failed half-way gets what it made undone, if empty, and applies it again: both
  just start. CI now runs the tests on MySQL 8.4 as well as 5.7.44.

## [3.2.1] - 2026-12-07

Signing in from a page of the account comes back to that page, so that a product's link
to `/account/products` lands on the Products tab. No migration: 3.2.0 runs on the same
database.

### Fixed

- **Signing in from a page of the account comes back to it.** A signed-out visit to a tab of
  the account page (`/account/products`, `/account/webdav`, …) or another of its pages led to
  the overview after signing in; it now leads back to the page, with its query, so that a
  product's link to `/account/products` lands there. A signed-out form post still leads to the
  overview, since the post cannot be repeated.

## [3.2.0] - 2026-12-07

Activation codes: batches of codes, made with the CLI, that grant a plan of a licence-only
product to the account that redeems them, in the product, on the account page or in the WeChat
mini program. The admin UI gets a Codes tab and shows each account's subscriptions, where an
admin grants plans and sets seats. Migration 6 applies when the server starts, and a 3.1.0
server cannot start on the migrated database: **back up a MySQL database with `mysqldump`
before upgrading**.

### Added

- **Activation codes** (`docs/account-api.md` 4). A code grants one plan (`month`, `quarter`,
  `year`) of one licence-only product to the account that redeems it, once; codes never
  expire, and one that is not redeemed may be passed on. They are 20 characters of Crockford's
  base32 in groups of five, typed loosely (case, hyphens and spaces do not matter; `I`, `L` and
  `O` read as `1`, `1` and `0`), and stored as SHA-256 only. `gono-cloud codes create
  --product P --plan PLAN --count N --batch NAME` makes a batch of up to 10,000 and prints its
  codes once, as CSV; `codes list`, `codes show CODE`, `codes disable NAME` (refuses the
  batch's unused codes) and `codes enable NAME` manage them. Devices redeem with
  `POST /gono/v1/codes/redeem` (`200` with the product, the plan and the entitlement;
  `404 code_invalid`, `409 code_used` with `by_this_account`, `429 rate_limited` with
  `Retry-After`), the account page on its Products tab, and the WeChat mini program with
  `POST /gono/v1/wechat/codes/redeem` and its session alone. A redemption adds a grant with
  source `code` and the batch's name in the same transaction that marks the code used. Failed
  attempts count against the account (10, then one every 5 minutes) and the client's address
  (30, then one a minute), shared by the three. The database gains `code_batches` and `codes`
  (migration 6, applied when the server starts). `gono-account` gains `Server::redeem_code`.
- **Subscriptions and codes in the admin UI.** While the server issues licences, the page of an
  account shows each licence-only product with its subscription, seats and grants, and grants a
  plan or sets the seats; the new Codes tab (`<admin.path>/codes`) lists the batches with how
  many codes were redeemed, disables and enables them, and looks a code up (sent with a POST,
  so that it stays out of URLs). Batches are made with the CLI only.

## [3.1.0] - 2026-12-07

Products of their own and licences: Input Show joins as a licence-only product whose devices
sign in to an account to hold a licence the server signs, with entitlements and seats that
administrators grant; every server with an HTTPS origin registers devices, with or without the
relay; the WeChat mini program gets subscription messages; and a deleted account leaves what
the law asks to keep (its audit records for 180 days, its orders for three years) while its
files are erased after `storage.deleted_retention_days`. Migrations 2 to 5 apply when the
server starts, and a 3.0.0 server cannot start on the migrated database: **back up a MySQL
database with `mysqldump` before upgrading**, since the install script copies only SQLite
databases.

**Desk Show devices move from the product `input-show` to `desk-show`** (migration 3, applied
when the server starts). `input-show` now names Input Show, a licence-only product without
remote access. Desk Show builds must send `desk-show` before they sign in to this release: a
build that still sends `input-show` registers as an Input Show device and loses remote access.

### Added

- **Products and their classes** (`docs/connect-protocol.md` 1.4). The server knows the
  products devices register as: `desk-show` and `gono-md` are remote-access products, as is any
  product it does not know; `input-show` is licence-only. A licence-only device registers to
  an account only to hold the product's licence: registering needs neither the direct
  connection service nor two-step verification, and the consent page says that the device
  signs in to the account. Its credential gets no control channel (`GET /gono/v1/ws` answers
  `403`), no relay and no files, and it can still sign out (`DELETE /gono/v1/device`). Its
  registration, sign-out and revocation log no events and queue no mini program messages, and
  the account page and the mini program's device list (`GET /gono/v1/wechat/devices`,
  `devices/<endpoint_id>`) leave it out.

- **Entitlements, seats and licences** (`docs/account-api.md`). An account's entitlement to a
  product says until when it has paid (`paid_until`) and how many of its devices may hold a
  licence at once (5 seats by default, at most 50). Admins grant 1, 3 or 12 calendar months
  and change the seats with `gono-cloud user entitlement NAME --product P [--grant PLAN]
  [--seats N]`, which also shows the entitlement, its devices and its grants. With `[licence]`
  and a key made by `gono-cloud licence keygen` (never replaced; `licence public-key` prints
  it), the server issues licence tokens: Ed25519-signed, carrying the key ID, the issuer, the
  product, a random account ID, the device's key and `expires_at`, which never passes the
  paid-up date plus `licence.grace_days`. Products check them offline; `gono-account`'s
  `licence::Verifier` does, and a test vector pins the format. `serve` refuses to start while
  `[licence]` names a key file that does not exist. The database gains `entitlements`,
  `entitlement_grants` and `licences` (migration 4, applied when the server starts). The audit
  log gains `entitlement.granted`, `entitlement.seats_changed` and `licence.issued`.
- **The account API** for registered devices, authenticated with the device's app password:
  `GET /gono/v1/account` (entitlement, seats, the product's devices, this device's token),
  `POST /gono/v1/licence` (a token: `403 not_entitled`, `409 too_many_devices` with the devices,
  `404 not_offered` without `[licence]`) and `DELETE /gono/v1/devices/<endpoint id>` (signs out
  another device of the same licence-only product, freeing its seat). A device holds a seat
  while its latest token has not expired; signing it out, revoking it or moving it to another
  product frees the seat at once. `gono-account` gains `Server::{account, licence,
  remove_device}`.
- **The Products tab of the account page** (`/account/products`, listed while the server
  issues licences): each licence-only product with the account's subscription, seats and
  devices, each with "Remove" (`POST /account/devices/<endpoint id>/remove`). The WeChat mini
  program gets the same: `products` in `GET /gono/v1/wechat/account`,
  `GET /gono/v1/wechat/products/<product>`, and
  `POST /gono/v1/wechat/products/<product>/devices/<endpoint_id>/remove` with a fresh code.

- **Subscription messages of the WeChat mini program** (`[wechat.templates]`, none by default).
  The server tells the WeChat bound to an account that a device was added (`device_added`), that
  devices were revoked, with by whom (`device_revoked`, one message for those revoked together),
  and that services were turned on (`services_enabled`), as one-time subscription messages. Each
  message has a template of the mini program's console and a mapping of its values to the
  template's keywords, which `config check` checks against the keyword types;
  `wechat.message_state` picks the version of the mini program a message opens. The mini program
  reads the templates and the sends left with `GET /gono/v1/wechat/subscriptions` and reports
  what the user accepted with `POST /gono/v1/wechat/subscriptions {accepted}`; the server counts
  one send per acceptance, up to 50 per message. The changes queue the messages in their own
  transactions, also from the CLI, taking a send; the server sends them with the mini program's
  access token (`getStableAccessToken`), forgets the count when WeChat says none is left (43101),
  and drops what it could not send within an hour. Times are China Standard Time. The database
  gains `mp_subscriptions` and `mp_messages` (migration 2, applied when the server starts).

- **Orders** (`orders`, migration 5): what an account bought, through which payment channel,
  for how much, and where the order stands (pending, paid, refunded, closed). Transaction
  records must be kept for three years, so orders do not go with their account: the server
  deletes the orders of a deleted account three years after their last change, and keeps those
  of live accounts. Nothing places orders yet; payments will.
- **`storage.deleted_retention_days`** (default 7, at most 3650): the server erases the files of
  a deleted account from `deleted/` after this many days; 0 erases them at the next cleanup
  pass (every 10 minutes).

### Changed

- **The files of deleted accounts are erased.** `deleted/` used to keep them until an
  administrator removed them; the server now erases each tree after
  `storage.deleted_retention_days` (7 days by default), whoever deleted the account. Raise the
  setting before upgrading to keep them longer.
- **Audit records outlive their account** (migration 5). Network logs must be kept for six
  months, so deleting an account no longer deletes its audit records: they stay until the audit
  retention ends (180 days), and `account.deleted` (actor `admin`, `cli` or `server` after a
  deletion request) names the username and how the account was made. The admin UI shows a
  deleted account in the relay's records by its id. Old audit records and device events are
  now purged by the server's cleanup task, whether or not the account service runs, instead
  of the account service.
- **Accounts made by a sign-up delete themselves with or without a password.** An account made
  with WeChat, Google or GitHub that set a web login password could only be deleted by an
  administrator; now it asks for its deletion on the account page, confirming with its
  password, or in the mini program. Accounts an admin or the CLI made with a password, and
  admins, still cannot. During the 7 days, signing in with the password also leads to the page
  that undoes the deletion; undoing it asks for the second step when the account has two-step
  verification. The mini program's account gains `can_delete`.

- **Device registration no longer needs the relay.** Every server whose `server.base_url` is
  HTTPS offers the account service under `/gono/v1/`: the discovery document, registration
  (`login`, `login/poll`, `login/wechat`) and signing out (`DELETE /gono/v1/device`). Remote
  access (the control channel `GET /gono/v1/ws` and the relay's admission of registered
  devices) still needs `relay.enabled`. Without the relay the discovery document leaves out
  `websocket` and `relay_url`, a device of a remote-access product is refused at
  `POST /gono/v1/login` with `404 not_offered`, and the account page and the mini program say
  that direct connections are not offered, as before. `wechat.mobile_apps` now warns when
  `server.base_url` is not HTTPS instead of when the relay is off.
- **Each remote-access product has a directory of its own** in an account. A device sees,
  connects to, looks up and pairs with the devices of its own product only, and hears only of
  their additions, revocations, approvals, presence and pairing requests; another product's
  device is `not_found`. Events logged before this release reach every device of the account.
  Logged events (`device_events`) gain the product of the device they are about.
- **Device caps per product.** The remote-access products of an account share the cap of 50
  registered devices; each licence-only product has a cap of 50 of its own. A device that
  registers again as another product moves to that product, if its cap has room.

## [3.0.0] - 2026-11-26

Ways to sign in besides the web login password: a WeChat mini program, Google, GitHub and
WeChat on the web, and WeChat in the products' phone apps, with sign-up by these identities
where the configuration allows it. Also email addresses and password resets by mail, services
that administrators turn on per account, and MySQL as an alternative to SQLite. **The database
starts anew**: a database of 2.0.x cannot be migrated to 3.0.0, so an upgrade from 2.0.x starts
with a new database, new accounts and new app passwords, while the configuration and the files
stay. The install script stops before it changes anything when it finds 2.x; "Upgrading from
1.x or 2.x" in `docs/deployment.md` describes the steps, among them removing the
`path = "/apps/manage"` that the install script of 2.0 wrote, which 3.0.0 refuses. **Every new
account starts with no service, the first admin included**: turn them on in `/manage/` or with
`gono-cloud user services NAME --enable all`. The account page moves to `/account/` and the
admin UI to `/manage/`.

### Added

- **WeChat login for phone apps** (`[[wechat.mobile_apps]]`, none by default). A phone app of the
  mini program's Open Platform account grants its own device registration with WeChat's login
  (OpenSDK `SendAuth`) instead of the browser: `POST /gono/v1/login/wechat {token, app_id, code}`
  (connect protocol 4.6). The server exchanges the code with the app's AppSecret
  (`sns/oauth2/access_token`), finds the account by the app's identity or by the unionid of the
  account's WeChat in the mini program, binds the app's identity to it (`identity.bound` with
  `how: "unionid"`), and grants the registration with the consent page's checks
  (`service_not_enabled`, `two_factor_required`, `too_many_devices`, ...). A WeChat bound to no
  account gets `{"account": null}`. The answer of `POST /gono/v1/login` lists the apps' AppIDs
  under `wechat.apps`; `gono-connect` offers `PendingRegistration::wechat_apps` and
  `sign_in_with_wechat`. Unbinding WeChat takes the account's identities of the same unionid
  along, and they count as one way in. `config check` lists the apps and their secret files.

- **Sign-up with a third-party identity** (`allow_signup` in `[oauth.google]`, `[oauth.github]` and
  `[wechat]`, off by default). An identity bound to no account may create one: on the web after
  Google or GitHub ("Create an account", `/login/signup`), in the mini program with `POST
  /gono/v1/wechat/signup`. The account gets a generated username (`gg`, `gh` or `wx` and 8 random
  letters and digits, never a retired one), the provider's name (or 新用户) as display name, no web
  login password and no service; `created_via` names the provider, and the audit log records
  `account.created` and `identity.bound` with `how: "signup"`. 5 sign-ups a day per network and 200
  for the server. `[sign_in] terms_url` adds terms to accept. The username can be changed (account
  page, `POST /gono/v1/wechat/account`) once a day until an app password or a device uses it
  (`account.renamed`). An account without a password deletes itself (account page, `POST
  /gono/v1/wechat/account/delete`): disabled at once, undone by a sign-in within 7 days
  (`/login/restore`, `account/restore`; `account.deletion_requested`, `account.deletion_cancelled`),
  then deleted with its files and devices by the server. The admin UI marks self-service accounts,
  filters them (`/manage/users?filter=self-service`), shows how every account was made and a pending
  deletion, which it undoes or carries out at once.

- **WeChat sign-in on the web** (`[wechat] web_sign_in`, off by default). The sign-in pages
  (`/login`, the Login Flow v2 page, `/manage/login`) offer "Scan with WeChat": a QR code of
  `{qr_url_prefix}<ticket>` for this browser (2 minutes, renewed while the page is open, bound to it
  by the `__Host-gono_wechat` cookie), which the mini program locks with `POST /gono/v1/wechat/scan`
  (answering the account, the browser's name and whether it is on the phone's network) and confirms
  with `POST /gono/v1/wechat/confirm`, which returns 6 digits. The digits are always typed into the
  browser (2 minutes, 3 tries, wrong ones counted like failed sign-ins), so a forwarded or phished
  QR code signs in nothing. `deny` cancels, and `flow` reports the stage. The admin UI admits admin
  accounts only, and the account page confirms it is you the same way (`kind: "reauth"`). Without
  JavaScript the page reloads every 3 seconds while it waits; the script polls
  `/login/wechat/status` instead. Only digests of tickets, cookies and digits are stored
  (`wechat_sign_in_tickets`). See `docs/wechat-miniprogram.md`.

- **Google and GitHub sign-in** (`[oauth.google]`, `[oauth.github]`, off by default). `/login`, the
  Login Flow v2 page and `/manage/login` offer "Sign in with Google" and "Sign in with GitHub" next
  to the password (forms that need no JavaScript): Google through OpenID Connect (scopes `openid
  email profile`, PKCE `S256`, a nonce, the ID token's `iss`, `aud`, `exp` and `nonce` checked),
  GitHub through an OAuth app (scope `user:email`, PKCE, the numeric user id as the identity). A
  bound identity signs in without two-step verification; one bound to no account is bound
  automatically when the provider verified an address that an account here proved with a code (the
  address gets a notice; `identity.bound` with `how: "email"`), and otherwise leads to a page that
  binds it after a password sign-in. The state is random, single use, 10 minutes, and bound to a
  cookie of the browser (`__Host-gono_oauth`); failed callbacks count against the client address.
  The account page binds Google and GitHub, confirms it is you with a fresh sign-in of a bound one,
  and lets an account without a password set its first one after such a sign-in (`password.set`).
  The admin UI gives sessions to admin accounts only. Client secrets are read from
  `client_secret_file`; `config check` prints the redirect URIs
  (`<base_url>/login/oauth/<provider>/callback`) and warns about plain-http `base_url`. Access
  tokens are revoked at once and never kept. See "Google and GitHub sign-in" in
  `docs/deployment.md`.

- **Ways to sign in** (`plan/third-party-sign-in-design.md`). Accounts sign in with their web login
  password, with third-party identities (the WeChat of the mini program today; Google, GitHub and
  WeChat on the web follow), or with both, and always keep one: the last identity of an account
  without a password cannot be unbound. The account page's overview gets a panel "Ways to sign in"
  that replaces the WeChat panel: the password, and each identity with since when it is bound,
  "Bind" and "Unbind" (a page that says what unbinding does). Its forms that change how the account
  signs in or is recovered (WeChat, the email address, two-step verification) ask to confirm it is
  you: the web login password, after which the same browser needs none for 5 minutes
  (`/account/confirm` confirms ahead); a wrong password typed into a form still fails. The admin UI
  lists each account's identities (provider, label or AppID, bound, last used) and unbinds them, and
  shows whether the account has a web password; the command line gains `user identities` and `user
  unlink NAME PROVIDER`. A password sign-in of an account without a password fails exactly like a
  wrong password, after the same Argon2 work. The audit log records `identity.bound` and
  `identity.unbound` with the provider and `how` (`account_page`, `mini_program`, `admin`, `cli`),
  replacing `wechat.bound` and `wechat.unbound`, and `password.set` when an account gets its first
  password. Accounts record how they were made (`users.created_via`: `cli` for the first admin and
  the command line, `admin` for the admin UI). The schema replaces `wechat_identities` and
  `wechat_signup_tokens` with `external_identities` and `pending_identities`; mini program sessions
  belong to an identity and end with it. The mini program's API answers as before.

- **Email addresses and password reset by mail** (`[smtp]`, off by default). With a mail server
  configured, users add an email address on the account page's overview with a 6-digit code
  sent to it (valid for 10 minutes and 5 tries; an address belongs to one account, stored in
  lower case), and reset a forgotten web login password from the sign-in page ("Forgot your
  password?", `/login/forgot` and `/login/reset`) with a code sent to that address. The page
  that sends the code answers the same whether or not the account exists or has an address. A
  reset ends the account's browser sessions and its sign-ins waiting for their second step, is
  recorded in the audit log (`password.reset`; adding and removing addresses as `email.bound`
  and `email.removed`) and mailed to the address; it leaves two-step verification alone, so the
  next sign-in still asks for the code. Replacing or removing the address needs the password and
  notifies the previous address. Codes are stored only as HMAC-SHA256 digests keyed with
  `two_factor.key_file` (without the file there are no email features, as without a mail
  server), so a copy of the database alone does not reveal a code still waiting. A reset code
  works only in the browser that asked for it: `/login/forgot` sets a random `gono_reset`
  cookie (`__Host-` on HTTPS) whose keyed digest the code is bound to, so a stranger who knows
  the username can neither try the owner's code nor end it with requests of their own; the
  reset page says when the browser has not asked for a code. Codes for adding addresses are
  limited to one a minute and ten a day per account; reset codes to one a minute and three a
  day per account and client network (/24 or /64) and twenty a day per account. Codes are
  mailed in plain text in the language of the page. Mail goes out
  over TLS (`security = "tls"`, port 465, the default) or STARTTLS, with the password read from
  `smtp.password_file`; unencrypted SMTP only to a mail server on this host. `config check`
  shows the settings without the password, and the admin UI shows each account's address. See
  "Email" in `docs/deployment.md`.
- **WeChat mini program sign-in** (`[wechat]`, off by default): users bind their WeChat to their
  account and then sign in to the mini program of `wechat.app_id` with it. On the account page's
  overview ("Ways to sign in") the user confirms with the web login password and gets a QR code of
  `<qr_url_prefix>bind/<ticket>`, valid for 10 minutes and once (a new one ends the previous one);
  the mini program that scans it exchanges its `wx.login()` code with WeChat (`jscode2session`)
  through `POST /gono/v1/wechat/session`, which answers a session for a bound WeChat and a signup
  token otherwise, and binds with `POST /gono/v1/wechat/bind`; `POST /gono/v1/wechat/bind/preview`
  names the ticket's account first, after `bind`'s checks and with its errors, using nothing up. An
  account has one WeChat of the AppID, and a WeChat one account. Every call that signs in or acts
  takes only WeChat on a phone (`ios`, `android`, `ohos`; `desktop_client` otherwise). `bind` also
  takes only the scenes of scanning (1011, 1047; `wrong_scene` otherwise) or a code that the mini
  program's own scanner read with the camera (`"source": "scan_code"`), a safeguard against
  forwarded codes, while `session` takes every scene, so that a bound WeChat signs in again however
  the mini program was opened (the chat list, after logging out, on a new phone); `signup` does as
  `session`. A session (`Authorization: Bearer`, 30 days after its last use, at most 5 per WeChat)
  reads the account's name and services through `GET /gono/v1/wechat/account` and nothing else, with
  which services this server offers at all (`offered`), whether the account has a web password and
  may still change its username (`has_password`, `can_change_username`), and since when the WeChat
  is bound (`wechat.bound_at`), also in the `account` of every answer that opens a session, and ends
  with `POST /gono/v1/wechat/logout`, unbinding (on the same page, in the admin UI or with the
  command line), and disabling or deleting the account. Failures are limited per client address like
  sign-ins. Tickets and tokens are stored only as digests; codes, tokens, openids and the AppSecret
  (read from `wechat.secret_file`) are never logged, WeChat's `session_key` is never kept. Any path
  below `/q/` answers a page that says to scan the code with WeChat, and `wechat.verify_file` serves
  the console's verification file at `/<its name>`. The audit log records `identity.bound` and
  `identity.unbound` (the AppID, never the openid); `config check` shows the settings without the
  secret, and the admin UI shows whether each account's WeChat is bound. See
  `docs/wechat-miniprogram.md` and "WeChat" in `docs/deployment.md`.
- **Devices and profile in the WeChat mini program** (`plan/wechat-miniprogram-design.md`, phase 2).
  `GET /gono/v1/wechat/devices` lists the devices of the session's account as the account page does
  (active, signed out and revoked), with their short IDs, readable product and platform names, and
  never an address; `GET /gono/v1/wechat/devices/<endpoint id>` shows one with the devices it
  introduced, as the account page's revocation step lists them. Other accounts' devices answer
  `not_found`. `POST /gono/v1/wechat/devices/<endpoint id>/sign-out` stops remote access for a
  device as the account page does (protocol 9.4), also for an account without direct connections,
  and `POST /gono/v1/wechat/devices/<endpoint id>/revoke` revokes it with the introduced devices
  ticked (`also`) after a second confirmation that repeats its ID (`confirm`); other devices get
  `device.revoked` with `by: "mini_program"`. Such actions need a fresh `wx.login()` code of the
  WeChat bound to the account (`not_permitted` for another WeChat's), in place of the account page's
  second step; each account may act 10 times a minute, and the audit log names the new actor
  `mini_program`. `POST /gono/v1/wechat/account` also changes the display name, with the account
  page's rules and the session alone, like the username. `POST /gono/v1/wechat/unbind` unbinds the
  WeChat and ends its sessions on every phone (`identity.unbound` with `how: "mini_program"`),
  unless it is the account's last way in (`last_sign_in`). The account page's WeChat panel says
  what the mini program can do; a session is still no credential for files, WebDAV, S3 or a
  page.
- **Services per account**: every account has five switches, all off for new accounts, the
  first admin included: `files` (the web file UI), `webdav` (WebDAV and the other endpoints of
  Nextcloud clients), `s3` (the S3 API), `direct` (remote access for devices, with the relay at
  a limited rate) and `relay` (the relay at the full rate, which needs `direct`). An account
  without services can still sign in to its account page. Turn them on with
  `gono-cloud user services NAME --enable LIST` (`all`, or a comma-separated list; `--disable`
  turns them off); `user list` shows them.
  - Without `webdav`, WebDAV, chunked uploads, OCS, notify_push and direct links answer `403`
    with "The WebDAV service is not enabled for this account." (never `401`, after which the
    Nextcloud apps forget the account); open push connections end at their next heartbeat, a
    device can still give its app password back, and the Login Flow v2 consent page says so
    instead of granting an app password the client could not use.
  - Without `s3`, requests signed with the account's access keys get `AccessDenied` ("S3 is not
    enabled for this account"; the signature is still checked first), its buckets answer
    nobody, anonymous readers and websites included, and their lifecycle rules wait.
  - Without `files`, `/apps/files/` (files and favorites) shows that the service is not
    enabled, and `/` leads to the account page instead.
  - Without `direct`, remote access is not available: the control channel refuses
    `connect`, `lookup` and pairing with the new error `service_not_enabled`, the relay
    refuses the account's devices, and the consent page refuses device registrations and ends
    them, so that the device's poll answers `404 {"error":"service_not_enabled"}` at once.
    With `direct` but without `relay`, the relay reads the devices at
    `relay.limited_bytes_per_sec` instead of the full rate; `welcome.account` and the
    `account` event say which (`"relay": "full"` or `"limited"`).
- **Devices learn whether their account has two-step verification**: `welcome.account` and the
  `account` event carry `two_factor`, whatever `connect.require_two_factor` says, and the event
  is sent again when it changes. Older servers omit it; devices treat that as unknown.
- **MySQL as the database**, as an alternative to the built-in SQLite: `[db] backend =
  "mysql"` with `url` (for example `mysql://gono@127.0.0.1:3306/gono_cloud`, never with the
  password) and `password_file`. MySQL 5.7.44 or later with InnoDB and utf8mb4; MariaDB is not
  supported. `init` creates the tables in an existing, empty database; `serve` refuses a
  database without them, an older server, a database that is not utf8mb4 and tables that are
  not InnoDB. Paths, names and keys compare byte for byte as on SQLite (`a` and `a ` are two
  files), writers of the server and the command line take turns, and ids are never handed out
  again. TLS to a remote server is built in (`?ssl-mode=verify_identity`); `config check`
  warns about a remote server without it. MySQL 8's `caching_sha2_password` needs TLS. See
  "Choosing the database" in `docs/deployment.md`, also for backups with `mysqldump`. SQLite
  stays the default.

### Changed

- **The account page moved to `/account/`** and has tabs: an overview with the account's
  services, two-step verification, display name and password, which every account has, and
  WebDAV (app passwords), S3, direct connections (remote devices) and relay (the rate, the
  devices connected and their sessions). A tab whose service the account lacks, or which the
  server does not offer, says so, and its forms answer `403` without the service, except that
  registered devices can always be revoked: without direct connections the tab still lists
  them for that. "Account" is in the masthead's navigation; without the files service the
  masthead has no search box, its logo and a sign-in without a page to return to lead to the
  account page. `/apps/account/` is gone.
- **The admin UI moved to `/manage/`** (`admin.path`; `/apps/manage` is refused now, like every
  path below `/apps`, which holds the pages of every account). Its user page has the
  account's services as switches, an admin's own included, and the list of users shows them.
- **The database schema changed in place and starts anew**: a database created by 2.0.x is
  refused (its migration checksum differs), and the install script stops, without changing
  anything, when it would upgrade a 2.x server; create the installation again as "Upgrading
  from 1.x or 2.x" in `docs/deployment.md` describes. Ids now come from a table of sequences
  instead of SQLite's AUTOINCREMENT, the same way on both databases.
- Paths are limited to 4096 bytes in total (each name still to 255 bytes), on every database;
  longer paths are refused like overlong names.

## [2.0.2] - 2026-11-18

Remote access no longer requires two-step verification by default while remote control is in
development, and releases are for Linux only. There are no database migrations: an upgrade
from 2.0.0 keeps the database, the accounts and the devices. To keep 2.0.0's behaviour, set
`require_two_factor = true` in a `[connect]` table. An installation of 2.0.0 on macOS keeps
running, but the install script no longer upgrades it.

2.0.1 was tagged but never released: its release workflow failed. 2.0.2 is the first release
after 2.0.0 and holds these changes.

### Changed

- **Remote access no longer requires two-step verification by default, for now.** A new
  `[connect]` table has `require_two_factor`, which defaults to false while remote control is
  in development: every enabled account can then register devices, find and reach its other
  devices and use the relay, and two-step verification stays voluntary (accounts that turn it
  on still enter a code at every web sign-in). The discovery document says
  `"two_factor_required": false`, and `config check`, the log of `serve` and the admin UI warn
  while the relay is enabled. **To keep 2.0.0's behaviour, set `require_two_factor = true`.**
  The default becomes true again before remote control is released.

### Removed

- **macOS releases**: releases after 2.0.0 have no macOS archives (`aarch64-apple-darwin`,
  `x86_64-apple-darwin`) and no launchd job, and the install script and the deployment guide
  cover Linux with systemd only. CI no longer builds or tests on macOS. An installation of 2.0.0
  on macOS keeps running, but cannot be upgraded with the install script.

## [2.0.0] - 2026-11-17

An S3-compatible API whose buckets are folders of the users' trees, a relay and remote access
for devices, two-step verification of web sign-ins, and an MD5 checksum of every file. **The
database starts anew**: a 1.x database cannot be migrated to 2.0.0, so an upgrade from 1.x
starts with a new database, new accounts and new app passwords, while the configuration and
the files stay. The install script stops before it changes anything when it finds 1.x;
"Upgrading from 1.x" in `docs/deployment.md` describes the steps. On `https` sites everyone
signs in to the web pages again once (their cookies are renamed). The admin UI moves to
`/apps/manage/` unless the configuration sets `admin.path`, as the one written by the 1.x
install script does (`/gono-admin`). Building from source needs Rust 1.100.

### Added

- A relay through which devices (Input Show, and later other Gono products) reach each other
  across the internet when they cannot connect directly: the iroh relay (`iroh-relay` 1.4.1),
  configured by a new `[relay]` table and off by default. `serve` runs it when
  `relay.enabled` is true, and `gono-cloud relay` runs it alone on a host of its own. It serves
  plain HTTP on `relay.bind` (`127.0.0.1:16103`) behind the reverse proxy, which needs a host
  name of its own for it (`relay.public_url`); QUIC address discovery (`relay.qad_bind`, UDP
  7842) uses a copy of that host name's certificate (`relay.tls_cert`, `relay.tls_key`) and
  reads it again every `relay.tls_reload_interval_secs`, taking a renewal up once the key
  belongs to the certificate (a hook caught between copying the two files leaves the previous
  pair in service, with a warning in the log). Only the devices listed in
  `relay.allowed_endpoints` may connect; `relay.max_client_bytes_per_sec` limits each
  connection. The packets are encrypted end to end between the devices. The admin UI's
  overview shows the relay, and its Relay page (`/apps/manage/relay`) the settings, the
  counters, the devices connected right now, the sessions devices reported with their path,
  and the revoked devices that tried to connect; `config check` shows its settings, and the
  install script takes
  `--relay-host` for fresh installs. See "The relay" in `docs/deployment.md` and
  `docs/reverse-proxy.md`. The binary grows by about 6.6 MB (static Linux build).
- Remote access for devices, the server side of `docs/connect-protocol.md`: with the relay
  enabled and an https `base_url`, `serve` answers under `/gono/v1/`. Devices register through
  the browser like a Nextcloud client (`/gono/v1/login`), proving their Ed25519 key; the consent
  page names the device and its short ID. A registered device gets a credential without file
  access, keeps a control channel open (`/gono/v1/ws`, a WebSocket the reverse proxy must
  forward like `/push/ws`), sees the account's other devices and their presence, gets their
  addresses only through recorded connection requests, and passes pairing requests and signed
  approvals between devices, refusing statements whose device names hide or reorder text or
  carry white space at their edges, or whose `platform` and `product` break protocol 2.1. The
  relay admits these devices besides `relay.allowed_endpoints`.
  Only accounts with two-step verification on have remote access. The account page lists the
  devices, and stops remote access for one that stays in use ("Stop remote access" signs it
  out, keeping its pairings);
  revoking one (account page, admin UI, `gono-cloud device revoke`) is final for its key, needs
  a second confirmation, disconnects it at once and tells the account's other devices. A device
  that signs out stays listed as signed out and can still be revoked; its key can register
  again only into the same account. Revoked keys stay revoked after their account is deleted,
  and the name of a deleted account that registered devices cannot be given to a new account
  (pairing statements name the account by it). An audit log records registrations, revocations,
  connection requests, pairings and reported sessions.

- **Two-step verification** (TOTP) of web sign-ins. Users turn it on on the account page with a
  QR code and keep ten recovery codes; every web sign-in (file UI, admin UI, the sign-in pages of
  Nextcloud apps and devices) then asks for a code at `/login/two-step`. Codes work once;
  wrong codes lock the step of the account for a while, and the account page shows them and
  the use of recovery codes. Turning it on ends the account's other browser sessions. Admins
  reset it in the admin UI, operators with `gono-cloud user reset-two-factor`. The secrets are
  encrypted with a key in the configuration directory, `two_factor.key_file`
  (`two-factor.key`), which the install script, `init` and `serve` create when missing; back it
  up with the configuration. App passwords are unaffected.
- **An S3-compatible API** (`docs/s3.md`), built on s3s 0.17: a bucket is a folder of its
  owner's tree, so files uploaded through S3 appear in WebDAV, the Nextcloud clients and the web
  file UI, and theirs in S3. Configured by a new `[s3]` table and off by default; `serve` runs it
  on `s3.bind` (`127.0.0.1:16104`) behind a host name of its own (`s3.public_url`). Clients sign
  with SigV4 (headers and presigned URLs, `aws-chunked` bodies with trailer checksums) using
  access keys created on the account page, in the admin UI or with `gono-cloud s3 key`; their
  secrets are encrypted with `two_factor.key_file`, which the S3 API therefore requires.
  Buckets are created there, with `gono-cloud s3 bucket`, or with `CreateBucket` (in
  `s3.bucket_folder`, `Buckets/` by default), or bound to existing folders. Objects keep their
  MD5 ETag, content type, user metadata and checksum until they are overwritten other than
  through S3; listings come from the metadata database in S3 key order; multipart uploads are
  staged in `s3-uploads/` of the data directory; completing one renames the first part into
  place and appends the others, on Linux with `copy_file_range` (shared data on XFS and btrfs). With `s3.allow_anonymous`, bucket owners can
  publish objects uploaded with the `public-read` ACL or a whole bucket, and allow anonymous
  listings; anonymous requests only read. With `s3.virtual_host_domain`, buckets are also
  addressed by host name (`<bucket>.s3.example.com`, virtual-hosted style; wildcard DNS and
  certificate needed), and path style keeps working. Browser applications get per-bucket CORS
  rules (`PutBucketCors`, `GetBucketCors`, `DeleteBucketCors`; preflight requests are answered
  before s3s) and form uploads signed with a POST policy (`PostObject`, with the `acl` field
  that s3s does not read itself, read ahead with s3s's own form parser and rules so that it is
  always the value the policy was checked against). Large copies use `UploadPartCopy` (whole objects or byte
  ranges); a repeated `CompleteMultipartUpload` (a retry after a lost answer) gets the first
  answer again, as from S3. Writes take the conditions `If-None-Match` (`*` or an ETag) and
  `If-Match` (an ETag or `*`). `ListBuckets` answers in pages. In `us-east-1`, a `CreateBucket` of one's own bucket
  succeeds and resets the bucket's ACL, as in S3. Responses carry a request id
  (`x-amz-request-id`, and `RequestId` in error documents), which the request log records.
  Multipart uploads take a checksum algorithm and type (`COMPOSITE` or `FULL_OBJECT`, the
  latter combined from the parts' CRCs), as current AWS SDKs send by default; objects keep
  their parts for `partNumber` reads and `GetObjectAttributes`. Objects and buckets take tags
  (`PutObjectTagging`, `x-amz-tagging`, `PutBucketTagging` and the rest). Lifecycle rules
  (`PutBucketLifecycleConfiguration`) expire objects after days or on a date, by prefix, tags
  and size, and give up old multipart uploads; unlike S3 they expire only files written
  through S3, counting from when they were written, never WebDAV files; writes and reads of
  an object a rule will expire answer with the date and the rule (`x-amz-expiration`). With
  `s3.website_domain`, buckets with a website configuration (`PutBucketWebsite`) are static
  sites at `<bucket>.<domain>`, with index and error documents and redirects. The account page
  and the admin UI show, read-only, each bucket's tag count, its lifecycle rules with what they
  delete, and its website address.
  `ListObjectVersions` lists each object as its only version, `null` (versioning is
  never enabled), which cleanup tools need. Keys need not be in Unicode NFC (names from older
  macOS are NFD): the tree stores the NFC name and S3 keeps the key's spelling
  (`files.s3_path`), in listings too. `mc anonymous set download` and `none` work: the anonymous-download bucket policy
  maps onto the bucket's anonymous access, and other policies answer `NotImplemented`. The web
  file UI offers "Copy public link" for files anyone can download through S3. The `mtime`
  metadata of rclone and other sync tools becomes the file's modification time, so WebDAV and
  the Nextcloud clients see the original time. The `gono_cloud` capability tells the Gono
  client the S3 endpoint, region and addressing (`gono_cloud.s3`). The acceptance suite drives
  it with the AWS SDK, and CI with the AWS CLI, rclone, mc and restic
  (`acceptance/scripts/s3-clients.sh`) and a selection of Ceph's s3-tests
  (`acceptance/scripts/s3-tests.sh`). `acceptance/scripts/s3-apps.sh` replays what Mastodon,
  Misskey, PeerTube and PicGo send, with their libraries; `acceptance/scripts/s3-load.sh`
  measures parallel uploads, also of several accounts and mixed with WebDAV.

- **Checksums**: the server records the MD5 of every file it writes (WebDAV and the Nextcloud
  clients, chunked uploads, the web file UI, single S3 uploads; partial updates are read
  again, copies keep it) and reports it as `oc:checksums` and `OC-Checksum` (`MD5:<hex>`). The
  capabilities announce MD5 (`checksums`), so clients send one with their uploads, and an
  upload whose `OC-Checksum` names another MD5 is refused with 400, as by Nextcloud. Files not
  written through S3 have their MD5 as S3 ETag. `gono-cloud rescan --checksums` computes the
  MD5s of files written before, or changed outside Gono Cloud. S3 multipart objects keep their
  multipart ETag and get no MD5.

### Changed

- **Rust 1.100** is needed to build from source (the newest stable release; s3s needs 1.96).
  CI no longer checks a separate minimum version, and release builds use 1.100.0.
- `config check` and `serve` no longer warn about an empty `relay.allowed_endpoints`, since
  `serve` admits the registered devices; `gono-cloud relay` on a host of its own still does.
- The credentials of devices registered for remote access are not listed among app passwords,
  and cannot be deleted as app passwords.

- **The database schema starts anew** in one file, `0001_initial.sql`, which also holds the
  tables of remote access (the device directory, its event log, the audit log, two-step
  verification) and of the S3 API. A database of 1.x is refused (its migration checksums
  differ) and must be created again with `gono-cloud init`; the install script stops, without
  changing anything, when it would upgrade a 1.x server (see "Upgrading from 1.x" in
  `docs/deployment.md`). Migrations are append-only from this release on.
- The web admin UI moves to `/apps/manage/` by default (`admin.path`), next to the web file UI
  and the account page; `admin.path` may now be `/apps/manage` although `/apps` is otherwise
  reserved. Configurations that set `path` keep their path: the one written by the install
  script of 1.0 to 1.2 sets `path = "/gono-admin"`; change it to `"/apps/manage"` or remove the
  line to move the admin UI, and adjust reverse proxy rules that restrict the old path.

- Database writes queue at an in-process write gate before they take a connection, instead of
  waiting in SQLite's busy handler while holding one: under many parallel uploads, reads
  (listings, PROPFIND, downloads) no longer wait for writers, and writes no longer come near
  `db.busy_timeout_secs`. With 256 parallel S3 uploads, reads during the burst took 0.2 ms at
  the median instead of 56 ms, and the longest write transaction 1 s instead of 3.3 s.

### Fixed

- rclone's WebDAV backend with `vendor = nextcloud` failed every upload: after the upload it
  asks the server for the file's SHA-1 (`PATCH` with `X-Recalculate-Hash`), which was refused
  with 415. The server now answers it with the checksum (`sha1` or `md5`), as Nextcloud does.
- The web file UI cut off the menu of the last files of a short folder at the bottom of the
  list, so their actions (rename, move, delete, and now "Copy public link") could not be
  reached there.
- A WebDAV `PUT` (also the Nextcloud clients' and the web file UI's uploads in one request)
  now syncs the folder after it renames the new file into place, as S3 writes and chunked
  uploads already did, so an upload that was answered survives a crash (on macOS the sync is
  an `F_FULLFSYNC`). Where the disk is the limit, this costs throughput: in
  `acceptance/scripts/s3-load.sh` with `WEBDAV=1` on macOS (5000 files of 2 KiB through S3 and
  as many through WebDAV at the same time), uploads per second fell from 155 to 127 at 4
  transfers per client and from 159 to 139 at 16, the median WebDAV write taking 54 ms instead
  of 38 ms and 194 ms instead of 164 ms; at 64 transfers, where the database writer is the
  limit, they stayed at about 150 (146 before, 151 after).

### Security

- On an `https` site, the cookies of web sessions, pending sign-ins and CSRF tokens are named
  with the `__Host-` prefix (`__Host-gono_session`, `__Host-gono_csrf`,
  `__Host-gono_two_step`), which browsers accept only from the site's own host. Pages served
  by another host of the same site (the S3 API serves files its users upload) could otherwise
  set a session cookie for the parent domain and sign a visitor's browser into another
  account. A request that carries one of these cookies twice now counts as signed out.
  Upgrading signs everyone out of the web pages once.

## [1.2.0] - 2026-11-12

A web file UI and account page in the browser, and every page in English or Chinese. There are
no database migrations. Upgrading turns the web file UI on: configurations written for 1.x have
no `[files_ui]` section, so `/` now leads to the sign-in page; add `[files_ui]` with
`enabled = false` to keep it off. The admin UI keeps its setting where the configuration sets
`enabled` in `[admin]`, as the one written by the 1.x install script does (`enabled = false`).

### Added

- A web file UI at `/apps/files/` (`/` leads there), on by default (`files_ui.enabled`). Users
  sign in at `/login` with their web login password and can browse, sort and search by name,
  preview images, video, audio and text, download files and folders (folders and selections
  as streamed `.zip` archives), upload (a form without JavaScript; drag and drop, folders and
  resumable chunked uploads with it), create folders, rename, move and delete (one or many
  entries), and mark favorites, which the apps see too. Everything works without JavaScript.
  Every change is a WebDAV operation of the server itself, so ETags, file ids, locks and
  notify_push behave as for the clients. User files never open as part of the site: downloads
  are attachments, and only images, video and audio are shown inline, with a type the server
  chooses.
- An account page at `/apps/account/`: users change their display name and web login password
  (the other browser sessions end) and create, view and revoke their own app passwords.
- Every browser page, the admin UI included, follows the browser's language (English or
  Chinese) and offers a light, dark or system theme.
- `/index.php/apps/files/` (Nextcloud's web address, which the apps link to) leads to the web
  file UI.

### Changed

- The web admin UI is on by default (`admin.enabled = true`). Installations that rely on the old
  default and do not want it must set `enabled = false` in `[admin]`.
- Every HTML page (sign-in, Login Flow, admin UI) has a new look and a shared masthead. Pages
  load one stylesheet and one script from `/apps/assets/` under content-hashed names; the
  Content-Security-Policy allows exactly that script by a per-response nonce and still no
  inline styles or scripts.

## [1.1.1] - 2026-11-11

Security fix for the direct download links added in 1.1.0. Every installation of 1.1.0 should
upgrade; there are no database migrations.

### Security

- User files no longer open as part of the site. Direct download links need no credentials and
  served a file with its own type, so a user could send an administrator a link to an HTML file
  whose scripts then ran on the server's origin, with the administrator's web session and
  access to the admin UI. File downloads through WebDAV and direct links are now sent with
  `Content-Disposition: attachment` (named after the file, not the link's token), and every
  response of the WebDAV routes and of direct links carries
  `Content-Security-Policy: default-src 'none'; sandbox` and `X-Content-Type-Options: nosniff`.
  1.0.0 had no direct links; its WebDAV downloads lacked these headers too, but reached a
  browser only with the file owner's app password.

## [1.1.0] - 2026-11-11

Fixes for the Nextcloud mobile apps found by testing them against 1.0.0, media streaming and
rclone uploads. Upgrading applies two database migrations; going back to 1.0.0 afterwards needs
the database backup that the install script takes before the upgrade (see "Upgrading" in
`docs/deployment.md`).

### Added

- Chunked upload accepts chunks named by byte range (`<start>-<end>`, the end inclusive), as
  rclone's Nextcloud backend sends them, so that `rclone` with `vendor = nextcloud` can upload
  files larger than its chunk size. The ranges must cover the file from byte 0 without gaps or
  overlaps; a session holds either numbered chunks or byte ranges.
- Direct download links (`POST /ocs/v2.php/apps/dav/api/v1/direct`, then
  `GET /remote.php/direct/<token>` without credentials), through which the Nextcloud mobile
  apps stream video and audio that is not downloaded yet; before, such files did not play. A
  link expires after 8 hours (at most a day) and ends with the app password that asked for it
  or the file it names.

### Changed

- The install script is attached to releases as `cloud.server.sh` instead of `install.sh`, and
  `https://gono.dev/cloud.server.sh` redirects to the one of the newest server release. Release
  1.0.0 carries both names.
- The server reports Nextcloud 32.0.0 instead of 30.0.0 in `status.php` and the capabilities.
  Nextcloud Android 35 no longer says the server has reached end of life and no longer
  lowercases the extensions of uploaded files.
- Large folders list much faster: dead properties are loaded once per entry and per listing in
  batches instead of one query per requested property and entry (20,000 entries with the
  Nextcloud iOS app's properties: 2 s instead of 15 s).
- The XML of WebDAV responses is gzipped for clients that send `Accept-Encoding: gzip`, as
  Nextcloud does for `PROPFIND` (a listing of 20,000 photos: 0.9 MB instead of 69 MB). File
  downloads are never compressed.

### Fixed

- Nextcloud Android can list the folders of users whose name contains `@`: hrefs leave `@`,
  `:`, `(` and `)` unencoded, as Nextcloud does, instead of writing `%40`, which the app could
  not match against the user name.
- A database error while checking credentials answers `503` instead of `401`. After a `401`
  the Nextcloud iOS app deleted the account from the device and Nextcloud Android discarded
  the stored password. The web login says the server is temporarily unavailable instead of
  "wrong username or password".
- Valid app passwords keep working from an address that has used up its failed attempts; only
  further wrong credentials get `429`. Before, one failing client (an old device, a WebDAV app
  set up with the web login password) locked out every device behind the same address. The web
  login has a limiter of its own.
- `PROPFIND` with `Depth: infinity` is answered like `Depth: 1`, as Nextcloud does, instead of
  `403`. Folders made available offline in the Nextcloud iOS app downloaded nothing.
- Uploads keep the creation time clients send in `X-OC-CTime`, reported as
  `nc:creation_time` and settable with `PROPPATCH` (a database migration adds the column).
  Nextcloud Android reported files that were already on the server as conflicts, for example
  after a reinstall or a lost response; images can still conflict, because their dimensions
  are not reported.
- A `MOVE` that assembles a chunked upload session without any chunk is refused with `400`
  unless a length of 0 was announced. Before, it replaced the destination with an empty file.

## [1.0.0] - 2026-11-10

First release of the rewrite on top of [dav-server-rs](https://github.com/messense/dav-server-rs).
It shares nothing with the legacy `v0.1.x` releases: there is no migration path from them, and
their tags stay as they are.

### Added

- WebDAV under `/remote.php/dav/files/<user>/` (and `/remote.php/webdav/`): `PROPFIND`, `GET`,
  `HEAD`, `PUT`, `MKCOL`, `COPY`, `MOVE`, `DELETE`, `PROPPATCH`, `LOCK` and `UNLOCK`, with
  Nextcloud live properties, `OC-*` headers, directory ETag propagation and lock timeouts.
- Nextcloud client protocol: `status.php`, capabilities and the OCS user endpoints, favorites
  with the `filter-files` REPORT, chunked upload v2, and Login Flow v2 with an explicit consent
  page that mints one app password per device.
- notify_push: real-time change notifications over WebSocket (`/push/ws`).
- Multiple users with web login passwords (Argon2) for the browser and app passwords for devices,
  optionally read-only, expiring or limited to mounted folders.
- Web admin UI (`admin.enabled`, `admin.path`): server overview, accounts, admin role, display
  names, web login passwords and app passwords.
- Command line: `init`, `serve`, `config check`, `user` (add, list, delete, set-password,
  enable, disable, promote, demote, set-display-name), `app-password` (add, list, delete) and
  `rescan` for files changed directly in the data directory.
- At least one enabled admin always remains: disabling, demoting or deleting the last one is
  refused.
- Management commands and `serve` refuse to run as root on an installation that belongs to the
  service user, so they cannot leave files behind that the service cannot write.
- Release archives for Linux (x86_64, aarch64; fully static musl binaries with mimalloc that run
  on any distribution, without glibc) and macOS (Apple silicon, Intel) with a hardened systemd
  unit, a launchd job (`cloud.gono.server`) and an install script
  that verifies the archive, creates a service user, runs `init` on fresh installs, backs the
  database up before upgrades and never deletes data when uninstalling.
- Documentation: deployment (`docs/deployment.md`), reverse proxies (`docs/reverse-proxy.md`),
  v1 scope and the mobile test checklist.

[Unreleased]: https://github.com/gonolab/gono.cloud/compare/server-v4.0.0...HEAD
[4.0.0]: https://github.com/gonolab/gono.cloud/compare/server-v3.3.0...server-v4.0.0
[3.3.0]: https://github.com/gonolab/gono.cloud/compare/server-v3.2.1...server-v3.3.0
[3.2.1]: https://github.com/gonolab/gono.cloud/compare/server-v3.2.0...server-v3.2.1
[3.2.0]: https://github.com/gonolab/gono.cloud/compare/server-v3.1.0...server-v3.2.0
[3.1.0]: https://github.com/gonolab/gono.cloud/compare/server-v3.0.0...server-v3.1.0
[3.0.0]: https://github.com/gonolab/gono.cloud/compare/server-v2.0.2...server-v3.0.0
[2.0.2]: https://github.com/gonolab/gono.cloud/compare/server-v2.0.0...server-v2.0.2
[2.0.0]: https://github.com/gonolab/gono.cloud/compare/server-v1.2.0...server-v2.0.0
[1.2.0]: https://github.com/gonolab/gono.cloud/compare/server-v1.1.1...server-v1.2.0
[1.1.1]: https://github.com/gonolab/gono.cloud/compare/server-v1.1.0...server-v1.1.1
[1.1.0]: https://github.com/gonolab/gono.cloud/compare/server-v1.0.0...server-v1.1.0
[1.0.0]: https://github.com/gonolab/gono.cloud/releases/tag/server-v1.0.0
