# Template T6: team seats

A team buys an app, or this server's services, for its members: an organization has a payer who
buys seats of the product, and members who accepted the payer's invitation; the payer assigns the
seats. A member with a seat gets the product's licence tokens and services as if it held the
entitlement itself. The engine does all of it from the configuration, so this template has no
plugin.

```text
team-seats/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-team/         # its public pages ([pages]): home, purchase text, footer
```

## How organizations work

- **An organization** has a name, one payer and members. An admin creates it and names its payer
  (the admin UI's Organizations tab, `gono-cloud org create`), and may later change the payer;
  the payer may hand it to another member too. An account is in one organization at a time.
- **Invitations.** The payer invites members on the Organization tab of the account page (or in
  the mini program): a link or a code of 12 characters, used once, valid for 7 days, which the
  payer may withdraw. A member may leave; the payer may remove members.
- **Buying.** The payer buys plans, upgrades and add-on seats of products with
  `organizations = true` for the organization, on the Organization tab; the orders and the
  entitlement are the organization's, not the payer's. On an organization's entitlement the seats
  of the tier (`seats`, plus add-on seats) count members, not devices. Credits and codes to give
  are not sold to organizations.
- **Auto-renewal.** Where a payment channel signs mandates (WeChat Pay with
  `[payments.wechat-pay.settings.papay]`), the payer may buy a plan with auto-renewal for the
  organization: each period's price includes the add-on seats it holds then, and the charge
  renews them with the plan. A higher price (more seats, a changed price) waits for the payer's
  consent; reminders and failure notices go to the payer. Handing the organization over or
  dissolving it ends auto-renewal; the new payer signs again.
- **Trials.** A plan with `trial = true` (`team-trial` here) is tried once per organization and
  product. With `trial_mandate = true` and `converts_to` the trial starts once the payer signed
  auto-renewal of that plan, which charges it when the trial ends; without, it simply ends.
- **Seats.** The payer assigns each seat to a member. A member with a seat gets licence tokens for
  up to `member_devices` devices and the services the tier opens (`services`), at once. Taking a
  seat back, or the member leaving, closes the services at once and frees the seat; the licences
  on the member's devices run until they expire. When the organization has fewer seats than it
  assigned (add-on seats ended, a smaller tier follows), the latest assignments are freed.
- **Seat history.** The server keeps who held which seat, from when to when, and why it ended;
  the payer sees it on the Organization tab, each member its own seats. A member whose seat ends
  (taken back, removed, fewer seats, the organization's time ended, dissolved) is told by mail;
  files it stored through the seat's services get the grace period of storage. A plugin of the
  product hears `member-joined`, `member-left`, `seat-assigned` and `seat-removed` with the
  member's account (`docs/plugins.md`, "Events"); start from T1's plugin to act on them.
- **Own and seat.** A member that also holds the product itself uses the better of the two: the
  active one, then the higher tier, then the later end; its own on a tie.
- **Bills.** An admin may make an organization postpaid (one currency, an optional monthly cap):
  its members' metered usage then goes on the organization's monthly bill, which the payer pays,
  or has charged as it is issued up to a cap per bill (automatic payment, where a channel charges
  varying amounts); an overdue bill takes the members' metered services to the free tier.
- **Deleting.** The payer's account cannot be deleted until it hands the organization over or
  dissolves it; a member's deletion just leaves. Dissolving needs every bill paid; the
  organization's time ends without a refund, and its orders and bills stay anonymized for the
  books.

`docs/deployment.md` ("Organizations") has the details.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-team` in
   `gono-cloud.toml`, the folder `pages/my-team` and the links in its pages.
2. Choose the seats of each tier (`seats`, at most 50 with add-on seats), the devices of each
   member (`member_devices`) and, if seats should open this server's services, `services`.
   Keep the trial plan, change its days, or remove it.
3. Set the prices in `[products.my-team.sale.prices.<currency>]`, the add-on seats in
   `seat_prices`, and the payment channels of the server (`[payments.*]`, `docs/deployment.md`).
4. Add the tables of `gono-cloud.toml` to the server's configuration and the pages to
   `[pages] dir`. `gono-cloud config check` shows the product.
5. Create the organizations of your customers: `gono-cloud org create "Acme" --payer alice`.

A product plugin is optional: to add rules (a webhook on every order), start from the plugin of
[subscription-licence](../subscription-licence/) and point `plugin` at it.
