# Template T5: metered usage

A cloud sells usage: bytes relayed at the full rate, bytes downloaded, storage by the day and
requests. Accounts top up prepaid credits that their usage spends by the hour, or an admin lets
an account pay afterwards on a monthly bill. A monthly plan can include an allowance of each meter.
The engine does all of it from the configuration, so this template has no plugin.

```text
metered-usage/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-cloud/        # its public pages ([pages]): home, purchase text, footer
```

## How usage is charged

- **Four meters**, counted per account by every instance and written every minute:
  - `relay_bytes`: bytes relayed between the account's devices at the full rate (the limited
    rate is free);
  - `download_bytes`: bytes downloaded over WebDAV, the web file UI and direct links (counted
    for the account that downloads) and from S3 (counted for the bucket's owner, anonymous
    downloads included);
  - `storage_gb_days`: what the account stores, sampled every hour;
  - `requests`: S3 requests, counted for the bucket's owner (or the access key's account).
- **Prices** are per unit (`unit`) in each currency of the sale. One product of a server has
  meters; its sale's `utc_offset` decides where a month starts.
- **Every hour** the server charges the hours that ended. Fractions of a cent are carried to the
  next hour, so nothing is lost or charged twice.
- **The monthly plan's allowance** (`included`) is free each month while a plan of the product
  runs: an amount a month for traffic and requests, a size stored for storage.
- **Services**: while its usage is paid for (credits left, or postpaid within its cap), an
  account may use the product's `services` (here the web files, WebDAV, S3 and the relay)
  without an admin switching them on. Every account with credits or a bill keeps the free tier:
  direct connections, with the relay at its limited rate. An admin's switches always hold.
- **Prepaid credits**: a paid order of a `credits = true` plan adds its list price to the
  account's credits. An account keeps one currency. When the credits run low (below a fifth of
  the last top-up) its user is told once, by mail and the `credits.low` event; once they are
  spent, the metered services fall to their free tier: the relay at its limited rate, and the
  file services closed (the files kept, with the grace period and notices of storage quotas).
  A top-up opens them again at once.
- **Postpaid bills**: an admin lets an account pay afterwards (the user page of the admin UI),
  with an optional cap a month. Its usage goes on a bill per month, issued when the month ends
  (`bill.issued`, a mail) and due `[billing] due_days` later; a reminder goes out a day before.
  A bill not paid by then is overdue (`bill.overdue`): the account falls to its free tier until
  it is paid. Usage beyond the cap is not billed, and the account falls to its free tier for the
  rest of the month. Bills are paid like orders, on the account's billing page or in the mini
  program.
- **Refunds**: refunding a top-up takes its credits back (the balance may go below zero); a full
  refund of a bill's order reopens the bill.
- **Deleting an account**: an unpaid bill stops it; the credits left are forfeited, and usage not
  yet billed is not charged. The ledger and the bills are kept without the account for
  `[billing] retention_years`, as orders are.

`docs/deployment.md` ("Metered usage") has the details.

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

Products that listen to events (`docs/plugins.md`) receive `credits-low`, `bill-issued` and
`bill-overdue`; the plugin of [subscription-licence](../subscription-licence/) shows how to
forward them to a webhook.
