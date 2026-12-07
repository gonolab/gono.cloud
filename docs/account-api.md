# The account API: entitlements, seats and licences

Licence-only products (`docs/connect-protocol.md` 1.4), Input Show first, register their devices
to a Gono Cloud account only to hold the product's licence. This document describes what such a
device asks of its account once it is registered, how the server decides who gets a licence,
and the licence token a device checks offline.

- **Entitlement.** An account may use a product's paid features until `paid_until`. An admin
  grants it with the command line today (activation codes and orders come later).
- **Seats.** At most `seats` devices of the account hold a licence of the product at once
  (5 unless an admin changes it, at most 50).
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
`gono_account::Server::{account, licence, remove_device, sign_out}`.

---

## 2. Calls

### 2.1 `GET /gono/v1/account`

The account as the device's product sees it: what the app shows on its account screen.

```json
{
  "username": "alice",
  "display_name": "Alice",
  "product": "input-show",
  "entitlement": { "plan": "year", "paid_until": 1830297600, "active": true },
  "seats": { "taken": 2, "limit": 5 },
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
  "licences_offered": true
}
```

| Field | Meaning |
|---|---|
| `product` | The device's product; everything else is about it |
| `entitlement` | The account's entitlement to the product, lapsed or not; `null` if it never had one. `plan` is the plan of the latest grant (`month`, `quarter`, `year`; other values may come). `active` is the server's view: `paid_until` plus the grace period has not passed |
| `seats` | `taken`: devices holding a licence that has not expired. `limit`: the entitlement's seats (5 without an entitlement) |
| `devices` | The account's registered devices of the product (not signed out, not revoked), this one included. `licensed_until` is set while the device holds a seat |
| `licence` | This device's latest token while it has not expired, else `null`. An app that lost its stored token gets it back here without taking a seat |
| `licences_offered` | Whether the server issues licences (`[licence]`) |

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

---

## 3. Entitlements and seats

An entitlement belongs to an account and a product. It has:

| Field | Meaning |
|---|---|
| `plan` | The plan of the latest grant |
| `paid_until` | UNIX seconds |
| `seats` | 1 to 50, default 5 |
| account ID | A random `a_` and 16 characters, made with the entitlement. Tokens carry it as `account`, so that devices can tell that two tokens belong to the same account without learning its name, email address or phone number |

**Grants.** A grant adds one, three or twelve calendar months (`month`, `quarter`, `year`) to
the later of now and `paid_until`. Months are calendar months in UTC; a day that the target
month does not have becomes its last day (January 31 plus one month is February 28 or 29).
Grants are kept, append-only, with their source (`admin`, `code`, `order`), what they came
from and who made them; each writes `entitlement.granted`.

**Seats.** A device holds a seat while its latest token has not expired. Signing a device out
(itself, from another device, on the account page, in the mini program), revoking it, or
registering it again as another product frees its seat at once. Lowering `seats` takes no seat
away: devices that hold one keep it while they renew, and new devices get one once fewer than
`seats` hold one. Changing seats writes `entitlement.seats_changed`.

**Lapsing.** When `paid_until` plus the grace period passes, the server issues no more tokens
(`403 not_entitled`) and the devices stop at the `expires_at` of the tokens they hold, which is
never later than that. A new grant makes the account active again; devices then ask for a token
and take seats as above.

**Administration.**

```bash
gono-cloud user entitlement alice --product input-show                 # show
gono-cloud user entitlement alice --product input-show --grant year    # add 12 months
gono-cloud user entitlement alice --product input-show --seats 10      # change the seats
```

`show` prints the plan, `paid_until` (active or lapsed), the seats taken, the account ID, the
devices with their licences, and the grants.

**Where users see it.** The account page's Products tab (`/account/products`, listed while the
server issues licences) shows each licence-only product with its entitlement, seats and
devices, each with "Remove". The WeChat mini program shows the same
(`docs/wechat-miniprogram.md`, "Products").

---

## 4. Licence tokens

### 4.1 Format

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
| `paid_until` | number | Paid up until then, for display |
| `issued_at` | number | When it was issued |
| `expires_at` | number | The device is licensed until then (exclusive) |
| `id` | string | The token's own ID, `l_` and 16 characters |

Times are UNIX seconds. New fields may appear in version 1; verifiers ignore fields they do not
know.

### 4.2 The verifier's rule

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
display; `expires_at` alone decides.

In Rust, `gono_account::licence::Verifier` implements the rule:

```rust
use gono_account::licence::{Verifier, parse_public_key};

let verifier = Verifier::new("https://cloud.example.com")
    .with_key("cloud-2026-12", parse_public_key(PUBLIC_KEY_HEX).unwrap());
let licence = verifier.verify(&token, "input-show", &my_device_id, now)?;
```

`Verifier::open` checks steps 1 to 3 only, to show what a device held after it expired.

**Clocks.** The device compares `expires_at` with its own clock. A product that needs more than
that can compare `issued_at` with the time it last saw, and treat a clock far behind as
suspect; the server does not require it.

### 4.3 The licence key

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

### 4.4 Test vector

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
{"v":1,"kid":"test-2026-12","issuer":"https://cloud.example.com","product":"input-show","account":"a_7Q2M9X4K8B1R5T3V","device":"8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c","plan":"year","paid_until":1830297600,"issued_at":1764892800,"expires_at":1767484800,"id":"l_Xq3MZb7RkT0aVd9L"}
```

Token:

```
eyJ2IjoxLCJraWQiOiJ0ZXN0LTIwMjYtMTIiLCJpc3N1ZXIiOiJodHRwczovL2Nsb3VkLmV4YW1wbGUuY29tIiwicHJvZHVjdCI6ImlucHV0LXNob3ciLCJhY2NvdW50IjoiYV83UTJNOVg0SzhCMVI1VDNWIiwiZGV2aWNlIjoiOGE4OGUzZGQ3NDA5ZjE5NWZkNTJkYjJkM2NiYTVkNzJjYTY3MDliZjFkOTQxMjFiZjM3NDg4MDFiNDBmNmY1YyIsInBsYW4iOiJ5ZWFyIiwicGFpZF91bnRpbCI6MTgzMDI5NzYwMCwiaXNzdWVkX2F0IjoxNzY0ODkyODAwLCJleHBpcmVzX2F0IjoxNzY3NDg0ODAwLCJpZCI6ImxfWHEzTVpiN1JrVDBhVmQ5TCJ9.mw8nWxYF2AsxRMkQ20h8VOq6SujUa5QC9A2W-XfDD0IitB-nMUZWXfU93O0yWcQv41pdNf122rj5tyLk8bGlBw
```

The token licenses the device for `input-show` at any time before `1767484800`
(2026-01-04T00:00:00Z) and is expired from then on; any other device, product, issuer or key ID
is refused, and so is the token with any byte of either part changed.

---

## 5. Audit

| Kind | Recorded when | Actor | Details |
|---|---|---|---|
| `entitlement.granted` | A grant (3) | admin, CLI | product, plan, the months it adds (`starts_at`, `ends_at`), source and what it came from |
| `entitlement.seats_changed` | The seats change (3) | admin, CLI | product, seats before and after |
| `licence.issued` | A device takes a seat (2.2) | device | product, plan, `expires_at`, seats; client IP |
| `device.removed` | A device is signed out, by itself, another device of the product, the user or the mini program (2.3, 2.4) | device, user, mini program | — |

## 6. Storage

| Table | Content |
|---|---|
| `entitlements` | One row per account and product: account ID, plan, `paid_until`, seats |
| `entitlement_grants` | The grants, append-only |
| `licences` | Each device's latest token: when it took its seat, when the token was issued and expires. Deleted when the device is signed out, revoked or moves to another product |
| `orders` | What the account bought: product, plan, payment channel and the channel's transaction id, amount and currency, status (`pending`, `paid`, `refunded`, `closed`). Nothing places orders yet; payments will, and a paid order's grant names it (`source` `order`) |

Deleting an account deletes its entitlements, grants and licences. Its orders stay three years
after their last change, as transaction records must, and its audit records 180 days
(`docs/deployment.md`, "Deleted accounts").
