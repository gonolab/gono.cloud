# The account API: entitlements, seats, activation codes and licences

Licence-only products (`docs/connect-protocol.md` 1.4, `docs/deployment.md` "Products") register
their devices to a Gono Cloud account only to hold the product's licence. This document describes
what such a device asks of its account once it is registered, how the server decides who gets a
licence, and the licence token a device checks offline.

- **Entitlement.** An account may use a product's paid features until `paid_until`. An admin
  grants it (admin UI or command line), the user redeems an activation code (4), or the user
  buys a plan (8).
- **Seats.** At most `seats` devices of the account hold a licence of the product at once
  (those of the entitlement's tier, 5 unless the configuration or an admin says otherwise, at
  most 50).
- **Plans and tiers** come from the server's configuration (`[products.<slug>]`): a plan adds
  calendar months or days of a tier, and a tier sets the seats and the features a licence
  carries. A product without tiers has one, `default`.
- **Licence token.** A token signed with the server's licence key that names the account, the
  device and how long the device is licensed. The product checks it offline with the public key
  it builds in.

The API lives with the account service: every server whose `server.base_url` is HTTPS serves it
under `/gono/v1/`, with or without the relay. Licences need `[licence]` as well; without it
the server issues none (`404 not_offered`).

---

## 1. Authentication

A device registers as any device does (`docs/connect-protocol.md` 4): Login Flow with the
consent page, or WeChat's login in a phone app. A licence-only product needs neither the
direct connection service nor two-step verification on the account. Registration gives the
device an app password; every call of this API authenticates with it, as
`DELETE /gono/v1/device` does:

```
Authorization: Basic base64(<username>:<device app password>)
```

| Status | Meaning | Device does |
|---|---|---|
| `401` | Wrong username or app password, or the device was signed out or revoked | Forget the credential; ask the user to sign in again |
| `403` (no body) | The app password is not a device's | Stop |
| `429` | Too many failed attempts from this address | Wait (`Retry-After`) |
| `503` | The database is unavailable | Retry later |

Failed attempts count against the same limiter as every other sign-in. Each call records the
device as seen, so lists show when a device last asked.

`gono-account` (the Rust client crate, without iroh) implements every call below: see
`gono_account::Server::{account, licence, redeem_code, remove_device, sign_out}`.

---

## 2. Calls

### 2.1 `GET /gono/v1/account`

The account as the device's product sees it: what the app shows on its account screen.

```json
{
  "username": "alice",
  "display_name": "Alice",
  "product": "example-app",
  "entitlement": {
    "plan": "pro-year", "tier": "pro", "paid_until": 1835481600, "active": true,
    "tier_until": 1830297600, "next_tier": "basic"
  },
  "seats": { "taken": 2, "limit": 12, "extra": 2, "extra_until": 1830297600 },
  "devices": [
    {
      "endpoint_id": "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
      "name": "Alice's MacBook",
      "platform": "macos",
      "version": "1.0.0",
      "registered_at": 1764892800,
      "last_seen_at": 1764896400,
      "licensed_until": 1767484800,
      "this_device": true
    }
  ],
  "licence": {
    "token": "eyJ2IjoxLC....mw8nWxYF...",
    "expires_at": 1767484800,
    "renew_after": 1765497600
  },
  "licences_offered": true,
  "storage": {
    "used": 5368709120, "uploads": 104857600, "quota": 53687091200,
    "read_only": false, "grace_ends_at": null
  }
}
```

| Field | Meaning |
|---|---|
| `product` | The device's product; everything else is about it |
| `entitlement` | The account's entitlement to the product, lapsed or not; `null` if it never had one. `plan` is the plan that runs now (after a lapse, the last that ran) and `tier` its tier, as the server's configuration names them; `paid_until` is the end of all its time, of any tier (3). `tier_until` is when `tier` ends, and `next_tier` the tier that runs after it, if another does; `trial` is `true` while a free trial runs. `active` is the server's view: `paid_until` plus the grace period has not passed, or the account holds a perpetual licence. `perpetual` is `true` while it holds a perpetual licence of the product, and `updates_until` (only then) is the end of the licence's update period: the end of the last time of the licence's tier or a higher one, which is `paid_until` unless time of a lower tier runs after it (3). `services` lists the services of the server the entitlement grants now (`files`, `webdav`, `s3`, `direct`, `relay`; `docs/deployment.md`, "Service grants"). `next_tier`, `trial`, `perpetual`, `updates_until` and `services` are left out when not set (`false` or empty), and by servers before 4.0; `tier_until` is always there. `organization` names the organization whose seat the account holds the product through (3), and is left out when the entitlement is the account's own |
| `seats` | `taken`: devices holding a licence that has not expired. `limit`: the entitlement's seats, add-on seats included (the product's without an entitlement; through an organization's seat, the product's `member_devices`). `extra` and `extra_until`: the add-on seats bought and when they end, while there are any |
| `devices` | The account's registered devices of the product (not signed out, not revoked), this one included. `licensed_until` is set while the device holds a seat |
| `licence` | This device's latest token while it has not expired, else `null`. An app that lost its stored token gets it back here without taking a seat |
| `licences_offered` | Whether the server issues licences (`[licence]`) |
| `storage` | What the account stores of its storage quota (`docs/deployment.md`, "Quotas"), in bytes: `used` counts its files and, while it has a quota, its unfinished uploads, of which `uploads`; `quota` is `null` when it is unlimited. `read_only` is `true` while it is over its quota. `grace_ends_at` is when its grace period ends, after which its files may be deleted: while it is over its quota, or its file services lapsed with files left; `null` without one. Servers before 4.0 leave `storage` out |

### 2.2 `POST /gono/v1/licence`

A licence token for the device. No body.

| Status | Body | Meaning |
|---|---|---|
| `200` | `{"token", "expires_at", "renew_after"}` | A new token |
| `403` | `{"error": "not_entitled"}` | The account has no active entitlement to the product |
| `409` | `{"error": "too_many_devices", "seats", "devices"}` | Other devices hold every seat; `devices` lists the product's devices as 2.1 does |
| `404` | `{"error": "not_offered"}` | The server issues no licences |

Rules, in one write transaction:

1. The entitlement must be active at the server's clock: `now < paid_until + grace`.
2. A device that holds a token that has not expired renews: it keeps its seat, also when the
   seats are all taken. Otherwise it takes a seat if fewer than `seats` other registered
   devices hold a token that has not expired; else `409 too_many_devices`.
3. The token expires at the earlier of `now + licence.lifetime_days` and
   `paid_until + licence.grace_days`. A token never outlives what was paid for, plus the grace.
4. `renew_after` is `now + licence.renew_after_days`, never later than `expires_at`.

Each call issues a new token and replaces the device's previous one on the server; tokens
issued before stay valid until they expire (they are checked offline). Taking a seat writes
`licence.issued` to the audit log; a renewal writes nothing.

**When to call.** After registering, when `renew_after` has passed (with some random delay,
so that devices do not all ask at once), and when the user asks. A device that cannot reach
the server keeps using its token until `expires_at`.

**`409 too_many_devices`.** The app shows `devices` and offers to remove one it no longer uses
(2.3), then asks again. The user can also remove devices on the account page or in the WeChat
mini program.

### 2.3 `DELETE /gono/v1/devices/<endpoint id>`

Signs out another device of the same account and product, which must be licence-only: its app
password is deleted and its seat is free at once. The token it holds stays valid until it
expires, so the token lifetime bounds how long a removed device stays licensed.

| Status | Meaning |
|---|---|
| `204` | Signed out |
| `404 {"error": "not_found"}` | Not a registered device of the account and product (signed out already, revoked, another account's or product's), or the caller itself: a device signs itself out with `DELETE /gono/v1/device` |

The removed device's next call gets `401` and signs in again; signing in again does not give
it a seat back until it asks for a licence and one is free.

### 2.4 `DELETE /gono/v1/device`

The device signs itself out (`docs/connect-protocol.md` 9.4); its seat is free at once. An app
calls it when the user signs out, and forgets its credential and token.

### 2.5 `POST /gono/v1/codes/redeem`

Redeems an activation code (4) for the device's account. The body is JSON of at most 4096
bytes:

```json
{ "code": "7K3QD-M9X2P-4HTVA-0BWRE" }
```

The code may be typed loosely: case, hyphens and white space do not matter, and `I`, `L` and
`O` count as `1`, `1` and `0`. A code may be for another product than the device's; it is
redeemed for the account all the same, and the answer names its product. Text that is no code
of the server goes to the plugin of the device's product, if it takes codes of its own
(`docs/plugins.md`, `redeem-foreign`); a plugin may also refuse a code of the server for its
product (`redeem`).

| Status | Body | Meaning |
|---|---|---|
| `200` | `{"product", "plan", "entitlement"}` | Redeemed: the code's product and plan, and the account's entitlement to the product afterwards (`entitlement` as in 2.1) |
| `404` | `{"error": "code_invalid"}` | No such code, not a code at all, or its batch is disabled |
| `409` | `{"error": "code_used", "by_this_account"}` | Redeemed before; `by_this_account` is `true` if this account redeemed it (a repeated request whose answer got lost: the plan is in the entitlement already) |
| `403` | `{"error": "code_refused", "reason", "message"}` | The product's plugin refused the code: `reason` for programs (`[a-z0-9-]`), `message` to show as it is, in the language of the request; a code of the server stays unused |
| `429` | `{"error": "rate_limited"}` | Too many failed attempts: wait `Retry-After` seconds |
| `400` | `{"error": "bad_request"}` | Not JSON, or over 4096 bytes |

```
200 OK
{
  "product": "example-app",
  "plan": "pro-year",
  "entitlement": { "plan": "pro-year", "tier": "pro", "paid_until": 1828224000, "active": true }
}
```

After `200`, a device without a token asks for one (2.2).

### 2.6 `POST /gono/v1/payments/<channel>/receipts`

Sends a receipt of an app store to the server, for the device's account: what a product sold
through a store channel does after the store took the payment (`docs/deployment.md`, "Store
channels"; `docs/plugins.md`, "Store channels"). The body is the store's receipt as the
channel's plugin expects it (its `Content-Type` is passed on), at most 64 KiB. The mini program
sends receipts of its virtual payment to the same path with its session
(`Authorization: Bearer`, `docs/wechat-miniprogram.md`).

The plugin verifies the receipt with the store; each purchase it proves is taken once, by the
store's transaction ID. A new one is an order of the channel at the store's amount, paid at
once, which grants the plan that `[payments.<channel>.skus]` maps the store's product ID to.

| Status | Body | Meaning |
|---|---|---|
| `200` | `{"purchases": [{"channel_ref", "sku", "outcome", "order"}]}` | Each purchase of the receipt: the store's transaction ID and product ID, what happened, and the server's order (`null` if none) |
| `422` | `{"error": "refused", "reason", "message"}` | The plugin or the store refused the receipt: `reason` for programs, `message` to show |
| `401`, `403` | | Not a registered device's app password, or not a mini program session |
| `404` | | No such channel, or one that takes no receipts |
| `413` | | Over 64 KiB |
| `503` | | The plugin or the store did not answer: send it again later |

`outcome` is `granted` (a new purchase: its time is granted), `known` (sent before: nothing
changed), `revoked` (the store refunded or revoked it: what it gave was taken back),
`unknown_sku` (the server does not sell the store's product ID), `taken` (another account sent
it first), `invalid` (the store's data is malformed) or `unsupported` (a purchase of the store's
test environment, which the channel does not take, or one the plugin describes in a way this
server does not know). Sending a receipt again is safe, and is how a device that lost an answer
finds out.

```
200 OK
{
  "purchases": [
    { "channel_ref": "1000000912345678", "sku": "com.example.app.pro.year",
      "outcome": "granted", "order": 42 }
  ]
}
```

---

## 3. Entitlements and seats

An entitlement belongs to an account and a product. It has:

| Field | Meaning |
|---|---|
| `plan` | The plan that runs now |
| `tier` | That plan's tier: the seats and features the entitlement has |
| `paid_until` | UNIX seconds: the end of its last time, of any tier; of a perpetual licence, the end of its update period unless a subscription of a lower tier runs after it |
| `seats` | 1 to 50: the tier's when the entitlement is made or its tier changes, else what an admin set; add-on seats come on top (8) |
| account ID | A random `a_` and 16 characters, made with the entitlement. Tokens carry it as `account`, so that devices can tell that two tokens belong to the same account without learning its name, email address or phone number |

**Grants and the time line.** A grant is an amount of time of its plan's tier: its calendar
months or days (months are calendar months in UTC; a day that the target month does not have
becomes its last day, so January 31 plus one month is February 28 or 29; days are 86,400
seconds each). The account's grants are laid out on a time line from now: the highest tier
runs first, grants of one tier one after the other in the order they were made, and a lower
tier's time resumes after the higher one ends. A grant of a higher tier therefore starts at
once and moves what is left of a lower tier after it; a grant of a lower tier starts when the
higher time ends. The entitlement's `plan` and `tier` are those of the time that runs now,
`tier_until` (2.1) is when it ends, and tokens never outlive it: when the tier changes, devices
take a token of the next one. An upgrade (8) replaces the lower tier's time instead.
Grants are kept, append-only, with their plan and tier, their source (`admin`, `code`, `order`,
`trial`), what they came from and who made them; each writes `entitlement.granted`. A refund
(8) revokes or shortens the grant of its order.

**Seats.** A device holds a seat while its latest token has not expired. Signing a device out
(itself, from another device, on the account page, in the mini program), revoking it, or
registering it again as another product frees its seat at once. Lowering `seats` takes no seat
away: devices that hold one keep it while they renew, and new devices get one once fewer than
`seats` hold one. Changing seats writes `entitlement.seats_changed`.

**Lapsing.** When `paid_until` plus the grace period passes, the server issues no more tokens
(`403 not_entitled`) and the devices stop at the `expires_at` of the tokens they hold, which is
never later than that. A new grant makes the account active again; devices then ask for a token
and take seats as above.

**Perpetual licences.** A plan of kind `perpetual` (`docs/deployment.md`, "Perpetual licences")
gives its tier for good with months of updates. The grant that first gives an account a tier's
perpetual plan makes its licence; later grants of the plan add update time to the time line
like any grant. The update period (`updates_until`) ends with the last time of the licence's tier
or a higher one: a subscription of such a tier covers the releases made while it runs, and the
update time it interrupts resumes after it, but time of a lower tier is no update time and runs
after it, so `paid_until` may be later than `updates_until`. The entitlement never lapses
while it holds the licence: when no time of the licence's tier or a higher one runs, its `plan`
and `tier` are the licence's, and tokens keep being issued, each for the server's full token
lifetime. Its tokens carry `perpetual` and `updates_until` (5.1); the product decides which of
its releases the update period covers. A `full` refund of the order that made the licence takes
it back (8). A licence of a lower tier is upgraded to a higher tier's perpetual plan for the
difference of the two plans' list prices (8): the licence moves to the higher tier at once, and
the update period starts again with the higher plan's.

**Services.** A product or tier with `services` grants those services of the server while its
time runs, beside the switches an admin sets (`docs/deployment.md`, "Service grants"); the
entitlement's `services` (2.1) lists them.

**Organizations.** A product with `organizations = true` may be bought by an organization, whose
payer assigns its seats to members (`docs/deployment.md`, "Organizations"). A member with a seat
holds the product as if the organization's entitlement were its own: 2.1 shows the organization's
plan, tier and time with `organization` set, its tokens are issued for up to `member_devices`
devices (`seats.limit`), and they carry the member's own account ID (`account`), never the
organization's. When the member also holds an entitlement of the product itself, the better one
counts at each moment (active first, then the higher tier, then the later end; its own at a tie).
A member that leaves or loses its seat keeps the tokens its devices hold until they expire, and
then gets `403 not_entitled` like any lapsed account. Nothing changes on the device's side: the
verifier's rule (5.2) is the same.

**Administration.** While the server issues licences, the admin UI's page of an account shows
each licence-only product with its entitlement, seats and grants, and grants a plan or sets the
seats. The command line does the same on any server:

```bash
gono-cloud user entitlement alice --product example-app                     # show
gono-cloud user entitlement alice --product example-app --grant pro-year   # add a plan
gono-cloud user entitlement alice --product example-app --seats 10         # change the seats
```

`show` prints the plan, the tier, `paid_until` (active or lapsed), the seats taken, the account ID,
the devices with their licences, and the grants.

**Where users see it.** The account page's Products tab (`/account/products`, listed while the
server issues licences) shows each licence-only product with its entitlement, seats and
devices, each with "Remove", and redeems activation codes. The WeChat mini program shows and
does the same (`docs/wechat-miniprogram.md`, `GET /gono/v1/wechat/products/<product>`).

---

## 4. Activation codes

An activation code grants one plan of one product to the account that redeems it, once. Codes
are sold or given away outside the server (a shop, a promotion); the buyer redeems one in the
product (2.5), on the account page or in the WeChat mini program.

- **Format.** 20 characters of Crockford's base32 (`0`–`9` and the letters but `I`, `L`, `O`
  and `U`), shown in groups of five: `7K3QD-M9X2P-4HTVA-0BWRE`, 100 random bits.
- **Batches.** Codes are made in named batches; a batch has one product (licence-only) and one
  of its plans. The server keeps each code's SHA-256 only, so the database never holds a usable
  code. A code of a plan the configuration no longer names is refused as `code_invalid` and
  stays unused.
- **No expiry.** A code stays valid until it is redeemed, and an unredeemed code may be passed
  on. Disabling a batch refuses its unredeemed codes until it is enabled again; codes redeemed
  before keep what they granted.
- **Redeeming** adds a grant with `source` `code` and the batch's name as what it came from
  (3), in the same transaction that marks the code used. A code stays used when its account is
  deleted.
- **Limits.** Failed attempts (unknown codes, malformed ones, codes of disabled batches, codes
  another account redeemed) count against the account, 10 at once and then one every 5 minutes,
  and against the client's address (an IPv6 /64), 30 at once and then one a minute. While
  either has none left, nothing is tried and the answer is `429` (the account page says to try
  again later). Device, account page and mini program share the limits. Repeating a code the
  account redeemed itself does not count.

**Administration.**

```bash
gono-cloud codes create --product example-app --plan pro-year --count 100 --batch launch-2026 > launch-2026.csv
gono-cloud codes list                          # batches: product, plan, redeemed of made, disabled
gono-cloud codes show 7K3QD-M9X2P-4HTVA-0BWRE  # its batch, and whether and by whom it was redeemed
gono-cloud codes disable launch-2026           # refuse its unused codes
gono-cloud codes enable launch-2026
```

`create` prints the codes once, as CSV (`code,product,plan,batch`) on standard output; keep the
file somewhere safe, since the server cannot show them again. A batch has 1 to 10,000 codes,
and its name is 1 to 64 of `a`–`z`, `0`–`9`, `.`, `_` and `-`, starting with a letter or digit.
The admin UI (`<admin.path>/codes`) lists the batches, disables and enables them, and looks a
code up; it does not make batches.

---

## 5. Licence tokens

### 5.1 Format

```
token     = base64url(payload) "." base64url(signature)      ; no padding
payload   = UTF-8 JSON object, at most 2048 bytes
signature = Ed25519(licence key, "gono-licence v1" || 0x00 || payload)
```

The construction is the one of the connect protocol's signed statements (2.3) with a context
of its own. There is no header to trust: the algorithm is always Ed25519, and the key ID sits
inside the signed payload. The context keeps a token from being taken for any other signed
statement, and the other way round. Verify the signature over the payload bytes as they arrive;
never re-serialize the JSON.

| Field | Type | Meaning |
|---|---|---|
| `v` | number | Payload version, `1`. Refuse others |
| `kid` | string | The ID of the key that signed it (`licence.key_id`) |
| `issuer` | string | The server origin, `https://cloud.example.com`: scheme and host in lower case, no path, no trailing slash, the port only if it is not the scheme's |
| `product` | string | The product it licenses |
| `account` | string | The account ID (3); paired devices may compare it |
| `device` | string | The device's key, 64 lowercase hex digits |
| `plan` | string | The latest grant's plan, for display |
| `tier` | string | That plan's tier (`default` for a product without tiers) |
| `features` | array of strings | The tier's features, at most 16, each `[a-z0-9][a-z0-9._-]{0,63}`; the product unlocks them |
| `paid_until` | number | Paid up until then, for display |
| `issued_at` | number | When it was issued |
| `expires_at` | number | The device is licensed until then (exclusive) |
| `id` | string | The token's own ID, `l_` and 16 characters |
| `perpetual` | boolean | `true` for a perpetual licence (3), which does not end with `paid_until`; left out otherwise |
| `updates_until` | number | Of a perpetual licence only: the end of its update period. The product runs with the licence's tier and features a release made before then (`Licence::covers_release`), and asks for a renewal of the updates in a later one |

Times are UNIX seconds. New fields may appear in version 1; verifiers ignore fields they do not
know.

**The plugin's fields.** A product whose plugin exports `licence-claims` (`docs/plugins.md`)
gets fields of its own in its tokens, beside the ones above: names of 1 to 32 `a-z`, `0-9` and
`_`, never one of the server's (the ones above), any JSON
value, at most 16 fields and 2048 bytes in all. They are signed with the rest; a verifier reads
them after the rule below holds (`gono_protocol::account::licence::Licence::claims`).

### 5.2 The verifier's rule

A product builds in the issuer it trusts and the public keys of that issuer by key ID. A token
licenses a device when all of these hold, in this order:

1. It is two base64url parts, the payload at most 2048 bytes, the signature 64 bytes, and the
   payload parses with `v` = 1.
2. `kid` names a key the product holds, and the signature verifies with that key over
   `"gono-licence v1" || 0x00 || payload`.
3. `issuer` is the trusted issuer, and `product` is the product.
4. `device` is the key of the device the token is checked for. A device checks its own key; a
   peer checks the key the other device authenticated with.
5. `now < expires_at`.

Nothing in the payload may be acted on before step 2 holds. `plan` and `paid_until` are for
display; `expires_at` alone decides whether the device is licensed, and `tier` and `features`
what it unlocks then (`Licence::has_feature`). A perpetual licence also needs the running
release to be one its update period covers: `Licence::covers_release(released_at)` with the
release date the product builds in.

In Rust, `gono_account::licence::Verifier` implements the rule:

```rust
use gono_account::licence::{Verifier, parse_public_key};

let verifier = Verifier::new("https://cloud.example.com")
    .with_key("cloud-2026-12", parse_public_key(PUBLIC_KEY_HEX).unwrap());
let licence = verifier.verify(&token, "example-app", &my_device_id, now)?;
let rich_clipboard = licence.has_feature("rich-clipboard");
```

`Verifier::open` checks steps 1 to 3 only, to show what a device held after it expired.

**Clocks.** The device compares `expires_at` with its own clock. A product that needs more than
that can compare `issued_at` with the time it last saw, and treat a clock far behind as
suspect; the server does not require it.

### 5.3 The licence key

```toml
[licence]
key_id = "cloud-2026-12"       # [a-z0-9][a-z0-9.-]{0,63}, built into the products
# key_file = "licence.key"     # relative to the configuration file
# lifetime_days = 30           # 1 to 366
# renew_after_days = 7         # 1 to lifetime_days
# grace_days = 0               # 0 to 31
```

```bash
gono-cloud licence keygen       # makes key_file once; refuses to replace it
gono-cloud licence public-key   # prints key_id and the public key (64 hex digits)
```

- The key file holds the 32-byte Ed25519 seed (raw, or 64 hex digits), mode `0640`. Run as
  root, `keygen` gives it the group of the configuration file, so that the service can read it.
- `serve` refuses to start when `[licence]` names a key file that does not exist: it never
  makes one by itself. A server without `[licence]` issues no licences.
- **Back it up** with the configuration, apart from the database. Products trust no other key:
  losing it means new builds of every product.
- **A key is never replaced.** To rotate, make a new key with a new `key_id` and a new
  `key_file`, ship product builds that trust both IDs, then switch `[licence]` to the new key.
  Tokens of the old key stay valid until they expire; products drop the old ID once no build
  needs it.
- `config check` shows the licence settings.

### 5.4 Test vector

Built in by `gono-server-core` (signing) and `gono-account` (verifying); a product's own
verifier should reproduce it.

| | |
|---|---|
| Seed | the bytes `00 01 02 ... 1f` |
| Key ID | `test-2026-12` |
| Public key | `03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8` |
| Issuer | `https://cloud.example.com` |
| Device | `8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c` |

Payload (exactly these bytes, no trailing newline):

```json
{"v":1,"kid":"test-2026-12","issuer":"https://cloud.example.com","product":"example-app","account":"a_7Q2M9X4K8B1R5T3V","device":"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c","plan":"pro-year","tier":"pro","features":["rich-clipboard"],"paid_until":1830297600,"issued_at":1764892800,"expires_at":1767484800,"id":"l_Xq3MZb7RkT0aVd9L"}
```

Token:

```
eyJ2IjoxLCJraWQiOiJ0ZXN0LTIwMjYtMTIiLCJpc3N1ZXIiOiJodHRwczovL2Nsb3VkLmV4YW1wbGUuY29tIiwicHJvZHVjdCI6ImV4YW1wbGUtYXBwIiwiYWNjb3VudCI6ImFfN1EyTTlYNEs4QjFSNVQzViIsImRldmljZSI6IjhhODhlM2RkNzQwOWYxOTVmZDUyZGIyZDNjYmE1ZDcyY2E2NzA5YmYxZDk0MTIxYmYzNzQ4ODAxYjQwZjZmNWMiLCJwbGFuIjoicHJvLXllYXIiLCJ0aWVyIjoicHJvIiwiZmVhdHVyZXMiOlsicmljaC1jbGlwYm9hcmQiXSwicGFpZF91bnRpbCI6MTgzMDI5NzYwMCwiaXNzdWVkX2F0IjoxNzY0ODkyODAwLCJleHBpcmVzX2F0IjoxNzY3NDg0ODAwLCJpZCI6ImxfWHEzTVpiN1JrVDBhVmQ5TCJ9.tWQVzhCDU_SP2Gc-DLYjwFcXFTn-WTN2E8OYGDrQBE9rkQLi2pKXer0iEic3kNrnI0d5_auUeFPcQ5vT7auHDw
```

The token licenses the device for `example-app` at any time before `1767484800`
(2026-01-04T00:00:00Z) and is expired from then on; any other device, product, issuer or key ID
is refused, and so is the token with any byte of either part changed.

---

## 6. Audit

| Kind | Recorded when | Actor | Details |
|---|---|---|---|
| `entitlement.granted` | A grant (3), also of a redeemed code (4) | admin, CLI; device, user, mini program | product, plan, tier, the time it adds (`starts_at`, `ends_at`), source and what it came from; client IP for the admin UI and codes |
| `entitlement.seats_changed` | The seats change (3) | admin, CLI | product, seats before and after |
| `licence.issued` | A device takes a seat (2.2) | device | product, plan, tier, `expires_at`, seats; client IP |
| `device.removed` | A device is signed out, by itself, another device of the product, the user or the mini program (2.3, 2.4) | device, user, mini program | — |
| `credits.currency` | An admin sets the currency of an account's billing account of a product, opening it (8) | admin; CLI for an organization's (`org`) | product, currency; the admin and client IP in the admin UI |
| `credits.adjusted` | An admin adds credits or takes them, in the admin UI (8) | admin | product, amount, currency, balance after, note; the admin and client IP |
| `credits.postpaid` | An admin lets an account pay a product afterwards, or takes that away (8) | admin; CLI for an organization's (`org`) | product, postpaid, cap; the admin and client IP in the admin UI |
| `credits.other_currency` | A top-up was paid in another currency than the account's credits: nothing was added, for a refund (8) | server | order, its currency, the credits' currency |

## 7. Storage

| Table | Content |
|---|---|
| `entitlements` | One row per account and product: account ID, plan, tier, `paid_until`, seats, and the end the account was last reminded of (8) |
| `code_batches` | Batches of activation codes: name, product, plan, size, who made it and when, when it was disabled; for codes bought to give (8), the order and the account that bought them |
| `codes` | Each code's SHA-256, its batch, and once redeemed the account and the time. The account becomes empty when it is deleted; the code stays used. A code bought to give is kept in clear too, for the order's page |
| `entitlement_grants` | The grants, append-only |
| `licences` | Each device's latest token: when it took its seat, when the token was issued and expires. Deleted when the device is signed out, revoked or moves to another product |
| `entitlement_periods` | The time line of each entitlement (3): which grant runs from when to when, with its tier and plan. Laid out again whenever a grant is added, revoked or shortened |
| `orders` | What the account bought (8): its kind (`plan`, `upgrade`, `seats`, `codes`), product, plan, quantity, payment channel and the channel's transaction id, the list price, the price, the credit of an upgrade, the amount paid and its currency, the coupon, whether the price is below the list price, what an upgrade or add-on seats replaced and when they end, status (`pending`, `paid`, `refunded`, `closed`). Payment channels place them; a paid order's grant names it (`source` `order`) |
| `refunds` | The refunds of an order: amount, what became of what the order gave (`full`, `keep`, `shrink`), the seconds taken back, the reason, who recorded it, the channel's id |
| `coupons` | Coupons made in bulk: product, code, batch, terms, who made them and when, when the batch was disabled |
| `coupon_uses` | Each order that used a coupon: `held` while it waits for payment, `used` once paid, with the discount |
| `trials_used` | The free trial each account had of each product. Goes with the account |
| `price_locks` | The offer price an account keeps for a plan of a product in a currency (8): amount, the paid order that set it. Goes with the account |
| `usage_counters` | Metered usage (8): per account, product with meters, meter, hour and instance, what was counted and how much of it was charged. Goes with the account; kept 400 days |
| `billing_accounts` | Each account's billing account of each product with meters: the currency of its credits, its balance, whether it pays afterwards and its cap a month, and whether and why the product's metered services are at their free tier, with the notices told. Goes with the account |
| `credit_entries` | The ledger of credits per product, append-only: top-ups, hourly usage, adjustments, refunds, the balance forfeited at the deletion, each with the balance after |
| `bills` | The monthly bills of postpaid accounts, one per product and month: number (`B`, its ID and eight letters), month, amount, what the cap forgave, state (`open`, `issued`, `overdue`, `paid`, `void`), due date, the order that paid it |
| `usage_charges` | What each hourly charge took per product and meter: the usage, what the allowance covered, the amount, the fraction carried to the next hour, and the ledger entry or bill it went to |
| `metered_services` | The services each product with meters grants and meters, written from the configuration when the server starts |

Deleting an account deletes its entitlements, grants, licences, price locks, trials, billing
account and usage counters. Its orders, their refunds and coupon uses, its credits ledger
(ending with the balance forfeited), usage charges and bills stay without the account (their
account becomes a random negative ID) for `[billing] retention_years` (10 by default) after
their last change, as transaction records must, and its audit records 180 days
(`docs/deployment.md`, "Deleted accounts"). Codes it bought to give stay valid.

---

## 8. Buying, and the pages products link to

A server sells the licence-only products that have a `[products.<slug>.sale]` table
(`docs/deployment.md`, "Licences"): list prices per currency for the plans it sells, and
optionally a launch offer, lower prices per currency for plans bought between two times. The
purchase page shows the currency of `?currency=` when the sale has prices in it, else the first
one a payment channel of the sale charges, else the first of the configuration.

- **What an account pays** for a plan is the lowest of its list price, its offer price while the
  offer runs, the price the account keeps for the plan, and the price with a coupon typed at
  checkout; never two of them at once. One function of the server prices every purchase, so
  the purchase page, the mini program and the order agree.
- **What can be bought.** A plan (its time goes on the time line, 3); an **upgrade** to a plan
  of a higher tier, which starts at once and replaces the lower tier's time: what is left of
  that time, as far as it was paid for in the same currency, is worth what it cost per day and
  is taken off the price (`credit`), recomputed when the payment lands; time that cost nothing
  (codes, admin grants, trials) or was paid in another currency moves to the new tier,
  shortened by the ratio of the tiers' prices; the upgrade is sold in the currency asked, and
  nothing is converted. The holder of a **perpetual licence** of a lower tier buys a perpetual
  plan of a higher tier as an upgrade for the difference of the two plans' list prices now,
  never below 0 (`licence_list` of the quote is the lower plan's): the difference is its list
  price, which the higher plan's offer (less the lower plan's list price) and coupons lower; the
  licence moves at once, and the lower tiers' update time is cut, not credited. A licence gives
  no credit toward a subscription, and a subscription none toward a perpetual plan
  (`perpetual`). **Add-on seats** (`seat_prices` per tier and currency, per seat and month) run
  until the current tier ends, prorated to the day (a day begun counts); buying more moves
  their end to the tier's. **Codes to give**: up to 100 activation codes of a plan, at the
  plan's price each, which the order's page shows once it is paid and anyone redeems as any
  code (4).
- **Coupons** take an amount or a percentage off the list price of plans, upgrades and codes to
  give, never add-on seats, within their plans, currencies, dates and uses (in all and per
  account). A coupon applies only where it gives the lowest price. An order holds its use while
  it waits for its payment (so that waiting orders cannot overrun the limits), takes it when
  paid and gives it back when closed unpaid. Case, spaces, hyphens and full-width characters
  do not matter.
- **Free trials.** A plan with `trial = true` is free, once per account and product: the
  purchase page and the mini program start it (`source` `trial`), and reminders name its end
  as a trial's. A trial with `trial_mandate = true` needs auto-renewal of the plan it
  `converts_to`: it starts when the buyer signed at the channel, auto-renewal charges the
  plan when the trial ends, and cancelling during the trial ends it at once.
- **Auto-renewal.** Where a channel of the sale signs mandates (WeChat Pay's 委托代扣), a plan
  can be bought with auto-renewal: the first period is paid now (a coupon counts for it only),
  and the channel charges each later period at what the account pays then, never more than it
  agreed to without its consent: a higher price waits until the account accepts it, or the
  subscription ends with the time paid. The account cancels on the purchase page or in the
  mini program at any time, and the time paid stays. One auto-renewal per account and
  product (`docs/deployment.md`, "Auto-renewal"). An upgrade moves auto-renewal of a lower
  plan to the upgrade's plan, asking for consent when its price is higher; a full refund of
  the upgrade moves it back.
- **Organizations.** The payer buys for an organization (`org=1` on the checkout) with
  auto-renewal too: each period's price includes the add-on seats the organization holds then,
  and the charge renews them with the plan. Handing the organization over or dissolving it ends
  the auto-renewal; the new payer signs again. A trial plan is tried once per organization and
  product, with `trial_mandate` as for an account. Credits and codes to give are not sold to
  organizations.
- **Automatic payment of bills.** An account postpaid for a product with meters (or an
  organization's payer, for the organization) may sign a mandate that pays each monthly bill of
  that product when it is issued, up to a cap per bill, through a channel that charges varying
  amounts; each product with meters has its own (`docs/deployment.md`, "Automatic payment of
  bills").
- **The product's plugin** (`docs/plugins.md`) may refuse a purchase or a trial with a reason
  the buyer reads (`may-buy`), change the time and seats of every grant (`adjust-grant`), and
  add bonus credits to a top-up (`top-up-bonus`), shown with the top-up in the ledger.
- **Refunds.** An admin refunds a paid order, in the admin UI or with the command line. An
  order paid through a payment channel is refunded through it first, under a refund number of
  the server's (`R` and digits and letters), and the refund is recorded when the channel
  confirms it, with the channel's ID of the refund, once; a refund the channel reports that
  nobody asked for (made in its own console) is recorded as reported, with `keep`. `full`
  takes back what the order gave:
  its grant (the time line is laid out without it), the price it kept, its add-on seats (their
  end goes back if none were bought since), its unredeemed codes; refunding an upgrade gives
  the lower tier's time back. `keep` gives money back and leaves the time. `shrink` keeps the
  part of a plan's or an upgrade's time that what is left paid for, in proportion. An order
  whose time a later upgrade took over as credit is refunded, with any of the three, only
  after that upgrade is refunded in full (`refund_upgrade_first`). Refunds add up to at most
  what was paid; recording one moves no money itself.
- **Keeping a price.** An order paid below the list price locks its price for the account, the
  plan and the currency, for good, after a lapse too: later orders of the plan pay it, whether
  the offer still runs or not. A lock is never changed afterwards, and goes with the account.
- **Paying.** An order is placed at what the account pays, and its payment channel reports the
  payment. The order is then marked paid, its plan granted (`source` `order`, 3) and its price
  locked in one transaction; a channel that reports twice grants nothing more. A payment that
  lands after its account was deleted marks the order paid and grants nothing, for a refund. A
  payment of a plan the configuration no longer names is refused and the order stays pending,
  to be fulfilled once the plan is back.
  Each order has a number (`G`, its ID and eight letters and digits) that names it at the
  channel, and waits 30 minutes for its payment; then it is closed, at the channel too. The
  channel charges the order's amount as it was placed (`docs/deployment.md`, "Payments"); an
  order that costs nothing is paid at once, without a channel. A payment is a single one
  unless the buyer chose auto-renewal.
- **Reminders.** Within five days of the end of a subscription to a product on sale, the
  products tab and the purchase page say that it ends soon, and the server mails the account's
  address once per end (`entitlements.reminded_until` records the end it told of), with the
  link to the purchase page. A grant moves the end; the new end is told in its turn. For a
  subscription that renews automatically, the mail says when and how much is charged, through
  which channel, and where to cancel.
- **Metered usage** (`docs/deployment.md`, "Metered usage"). A product with meters sells
  **credits**: a plan with `credits = true` is a top-up whose list price the paid order adds to
  the account's credits of that product; each product with meters is paid for on its own, with
  credits, bills and a ledger of its own. It is a plan order (`kind` `plan`) with neither an
  offer price, nor a kept price, nor a grant; it is refused in another currency than the
  account's credits (`other_currency`). Usage spends the credits by the hour. An account an admin lets pay
  afterwards gets a monthly **bill** instead, paid as an order of kind `plan` whose `plan` is
  the bill's number, at the bill's amount and currency; paying it marks the bill paid, a full
  refund of it reopens the bill. A refund of a top-up takes back its credits, as far as the
  refunds go. An unpaid bill (`unpaid_bill`) refuses the account's own deletion.

The products open these pages in the browser. Each signs the visitor in first if need be and
comes back to the page, except the purchase page, which shows its prices to anyone:

| Page | What it is |
|---|---|
| `/account/purchase/<product>` | The purchase page of a product the server sells: the account's subscription, a coupon field (`?coupon=`, which says whether it applies and why not), and each plan with what the account pays now (a price below the list price shows the list price struck through, and says whether it is the launch offer, the account's own price or the coupon's) and until when the subscription is paid if the plan is bought now (for a perpetual plan: until when its updates run, "Updates until, if bought now"); the upgrades to plans of a higher tier with their credit (to a higher tier's perpetual plan, for a holder of a lower licence: the difference of the list prices, with when its updates end); the free trial, once (`POST /account/purchase/<product>/trial`; with `org=1` the trial of the organization the account pays for, once per organization, back to the Organization tab); the price of an add-on seat. `404` for a product the server does not sell, one that is not licence-only, and on a server without licences. Signed out, it shows what everyone pays now and a button that signs in and comes back to it. The end of the launch offer is given in the sale's time zone. The operator's `_purchase.md` part (`docs/deployment.md`, "Product pages") follows the plans. Inside WeChat's own browser it asks the user to open it in their browser, where they can pay. With payment channels, it says how to pay ("One-time payment through WeChat Pay or Alipay. Auto-renewal through WeChat Pay."), offers the currencies they charge (`?currency=`), and links each plan, upgrade, add-on seats and codes to give to the checkout page. With auto-renewal on, it says through which channel, at what price and around when the next charge is, with "Cancel auto-renewal" and, while a higher price waits, "Accept the new price" (`POST /account/purchase/<product>/renewal`, `action` `cancel` or `accept`, `mandate`; the organization's auto-renewal, by its `mandate`, goes back to the Organization tab); `?renewal=<id>`, where signing sends the buyer back, asks the channel whether it is signed. The trial that needs auto-renewal links to its checkout. |
| `/account/purchase/<product>/checkout` | `?kind=plan\|upgrade\|seats\|codes&plan=&quantity=&currency=&coupon=`: what one purchase costs and does, above the pay button: the price (of a perpetual upgrade, the higher plan's list price and the licence's taken off), until when it runs if paid now (a perpetual plan: that the licence stays, and until when its updates run), the 30 minutes the order waits for its payment, where the refund rules are, and a box to agree to the terms of sale when the sale has `terms_url`, unticked. Then the methods of the sale's channels that fit the browser (QR codes on a computer, the channels' pages on a phone, none in WeChat's own browser), or "Place the order" when nothing is to be paid. `POST` it (`pay` = `<channel>:<method>` or `free`, `agree`) to place the order: a QR method leads to the order's page, a channel's page is opened from a page of the server's. For a plan, while a channel signs mandates and the account renews the product by no other, a second form offers auto-renewal: the first charge, the price of each later period, the next charge's date and the channel, the consent a higher price needs, how to cancel and the refund rules, with an unticked box to agree to it (`renew` = `<channel>`, `renew_agree`). `&trial=<plan>` is the checkout of a trial that needs auto-renewal: nothing charged now, its end, then the plan's price; signing shows the channel's QR code with "I have signed". `&org=1` (from the Organization tab) buys, renews automatically or tries for the organization the account pays for, at the organization's prices (its add-on seats in each renewal). |
| `/account/redeem` | The redeem form (4), the first panel of `/account/products`. |
| `/account/billing` | While the server meters usage: of one product with meters (`?product=<slug>`, the first by default; tabs switch between them when there are several), the account's credits or postpaid terms (and whether the product's metered services are at their free tier, and why), automatic payment of the product's bills for an account postpaid for it, this month's usage, charges and prices by meter (storage in GB-days), its bills, and the ledger (`?before=<entry>` pages back). A link to the product's purchase page tops up. `404` for a product without meters. |
| `/account/billing/autopay` | `POST` (`product`, the product with meters whose bills it pays, the first by default; `channel`, `cap` in major units, empty for the postpaid cap, which an account postpaid without a cap must give (`failed=autopay-cap`), `agree`, `org=1` for the organization the account pays for) starts automatic payment of the product's bills: the channel's page, or its QR code with "I have signed" (`GET /account/billing/autopay/<id>`, which asks the channel and goes back to the product's Billing tab or the Organization tab). `POST /account/billing/autopay/<id>/cancel` cancels it. Refusals go back to the tab with `?product=<slug>&failed=autopay-<code>` (`agree`, `cap`, `not_postpaid`, `renewing`, ...). |
| `/account/billing/bills/<number>` | One bill: its product (when several have meters), month, amount, dates and lines by meter, how automatic payment collects it (being charged, paid automatically, failed, above the cap), and while it is to be paid and not being charged the methods of its product's channels in its currency; `POST .../pay` (`pay` = `<channel>:<method>`) places the order that pays it and goes on as a checkout does. `404` for a bill of another account. |
| `/account/orders/<id>` | One order of the account: its number, what it bought, the prices, its refunds, and the codes it bought to give with whether each was redeemed. While it waits for its payment: the QR code to scan, "I have paid" (`POST .../check`, which asks the channel at once), "Continue to pay" (`POST .../pay`, for a channel's page) and "Cancel the order" (`POST .../cancel`, which closes it at the channel too); the page reloads itself when `GET .../status` (`{"status": "pending"}`) changes. `?check=1`, where a channel's page sends the buyer back, asks the channel first. The products tab lists the account's orders. `404` for an order of another account. |
| `continue` on the consent page | `/login/v2/flow/<login token>?continue=<path>`, the page a device's sign-in opens (`docs/connect-protocol.md` 4.2): once the user grants the device, the browser goes on to `<path>` instead of the page that says access was granted, so that 升级到 Pro on a device that is not signed in signs it in and opens the purchase page in one trip. Only a local path is taken: one leading `/`, not `//`, no `\`, no control characters, at most 1024 bytes, checked after decoding; anything else is ignored. The sign-in form, third-party sign-in, two-step verification and its enrolment come back to the page with it; `deny` and refusals show the usual pages. The device polls for its token as usual. |

---

## 9. Endpoints of the product's plugin

A product whose plugin exports `handle` (`docs/plugins.md`, "Endpoints") has endpoints of its
own below `/gono/v1/products/<product>/x/`, for its apps, with any method. A call with the
`Authorization` of section 1 reaches the plugin as the device (its account and its id) when the
device is of that product; a call without it reaches the plugin as nobody, for what the plugin
serves to anyone. What the plugin answers is up to the plugin; the server adds:

| Status | Body | Meaning |
|---|---|---|
| `404` | `{"error": "not_found"}` | No such product, its plugin serves no endpoints, or the plugin has no such endpoint |
| `403` | `{"error": "wrong_product"}` | The device is of another product |
| `401`, `403`, `429`, `503` | as in section 1 | The credential failed |
| `405` | `{"error": "method_not_allowed"}` | Not `GET`, `HEAD`, `POST`, `PUT`, `PATCH` or `DELETE` |
| `413` | `{"error": "too_large"}` | A body over 64 KiB |
| `414` | `{"error": "uri_too_long"}` | A query over 2048 bytes |
| `502` | `{"error": "plugin_failed"}` | The plugin failed, or answered something that is not JSON |

The request passes `Content-Type`, `Accept` and `User-Agent` to the plugin, and the language of
`Accept-Language` (`en` or `zh`). Answers are `no-store`.
