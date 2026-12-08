# Template T2: a perpetual licence

An app sells a licence for good: one payment, with a year of updates, on a number of devices at
once. Buyers pay on the account pages (or in the WeChat mini program), redeem activation codes and
try the product for free once; holders renew the updates at a lower price whenever they want the
new releases. The engine does all of it from the configuration, so this template has no plugin.

```text
perpetual-licence/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-tool/         # its public pages ([pages]): home, purchase text, footer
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
- **Reminders.** 5 days before the update period ends the account gets "updates end soon" by mail
  (and the event `entitlement-ending`); at its end the event `entitlement-lapsed`, which for a
  perpetual licence means the update period ended, not the licence.

## In the app

The licence token (docs/account-api.md, "Licences") carries `perpetual: true` and
`updates_until`, the end of the update period, beside the tier and its features. The token still
expires after the server's `[licence] lifetime_days` and is renewed as usual, so a device that
signs out loses it; the update period does not shorten it.

The app compares its own release date with `updates_until`: a build released before then runs with
the licence's features, a later one asks the user to renew the updates (the Rust protocol crate's
`Licence::covers_release` does it). The release date is the app's, built in; the server never
sees it.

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

A product plugin is optional: to add fields to the licence tokens or a webhook on every order,
start from the plugin of [subscription-licence](../subscription-licence/) and point `plugin` at it.
