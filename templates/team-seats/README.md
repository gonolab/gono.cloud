# Template T6: team seats

A team buys an app, or this server's services, for its members: an organization has a payer who
buys seats of the product, and members who accepted the payer's invitation; the payer assigns the
seats. A member with a seat gets the product's licence tokens and services as if it held the
entitlement itself. The engine does all of it from the configuration; an optional plugin puts
the organization in its members' licence tokens and tells the app's own server who joined, left
or holds a seat.

```text
team-seats/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-team/         # its public pages ([pages]): home, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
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
  member's account (`docs/plugins.md`, "Events"); this template's plugin acts on them (below).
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

## What the plugin adds

`plugin/` holds a sample product plugin (Rust, wasm32-wasip2). It is optional: without it the
template works as described above, and its app learns the organization only from the account
API. With it, `may-buy` may keep the product for organizations, `on-event` follows the
organization events (`member-joined`, `member-left`, `seat-assigned`, `seat-removed`, with the
member's account) and `licence-claims` adds to the tokens, each part off until its setting is set
in `[products.my-team.settings]`:

| Setting | What it does |
| --- | --- |
| `organizations_only` | A person's account cannot buy the product or start its trial (`organizations-only`, in the account's language): an organization's payer buys for the organization, whose purchases name it. Without it anyone may buy it, as `organizations = true` lets organizations do besides. |
| `seat_claims` | The licence tokens of a member with a seat carry `organization` (the organization's id) and `organization_name`, so the app knows offline which team's shared data to open (`Licence::claims`). The plugin keeps who holds a seat in its store, one key per member with a seat: up to 10 000 (the store's limit; beyond it a new seat's tokens go without the two fields, and the server log says so). It keeps them from the moment it is loaded, set or not, so turning the setting on later covers those seats; a seat assigned before the plugin was loaded counts from its next event. |
| `directory_url` | The four events are posted there as JSON, so the app's own server can add and remove members and seats: `{"id", "at", "kind", "organization": {"id", "name"}, "reason", "account": {"id", "username", "display_name"}}`, and `tier` for seats. `kind` is `member.joined`, `member.left`, `seat.assigned` or `seat.removed`; `username` and `display_name` are `null` once the account is gone. Its host goes in `http_hosts`; posts are signed with HMAC-SHA256 under the key `directory` when the product has it (`X-Gono-Signature`, hex; `X-Gono-Event` is the `id`). A failure is tried again later, for up to 7 days. |

To use it, build it and check what it exports:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2        # in plugin/, once its crate has your name
gono-cloud plugin check target/wasm32-wasip2/release/my_team.wasm
```

Copy the `.wasm` next to the configuration (`plugins/my-team.wasm`), and uncomment `plugin`,
`plugin_sha256` (the SHA-256 that `plugin check` printed), `http_hosts`, `keys` and the settings
in `gono-cloud.toml`; leave out `http_hosts`, `keys` and `directory_url` if only `seat_claims` is
wanted.

To make the crate yours, give it a `plugin/Cargo.toml` of its own, under your crate's name. The
one here takes its version, edition, dependencies and lints from this repository's workspace,
which a copy does not have; the SDK is not on crates.io and comes from the server's release:

```toml
[package]
name = "my-team"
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

`gono-cloud config check` shows the plugin, its hooks and its host; `gono-cloud plugin reload` (or
SIGHUP) loads a new build without a restart. The plugin's tests run natively (`cargo test`); the
server's repository loads the built component with fake services in
`crates/server/plugins/tests/templates/`.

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

For every event of the product, not only the organization's, the plugin of
[subscription-licence](../subscription-licence/) (T1) shows a webhook; its hooks combine with this
one's in one plugin.
