# The WeChat mini program API

Gono Cloud lets the users of a WeChat mini program bind their WeChat to their Gono Cloud
account and then sign in to the mini program with it. This document is for the developers of
that mini program: the endpoints with their requests and answers, the error codes, the rule
for scenes and platforms, sessions, the QR links, and what a deployment needs. How the operator
turns it on is in [deployment.md](deployment.md#wechat), what the reverse proxy forwards in
[reverse-proxy.md](reverse-proxy.md#the-wechat-mini-program).

- The server serves one mini program, the AppID of `wechat.app_id`. Its openids are bound to
  accounts: an account has at most one WeChat of that AppID, and a WeChat belongs to one
  account at most.
- Binding starts on the account page of the server (Overview, "Ways to sign in"): the user
  confirms with the web login password, and the page shows a QR code that the user scans with
  WeChat on the phone. It opens the mini program, which signs in and binds. Unbinding is done on
  the same page, in the mini program, in the admin UI, or with `gono-cloud user unlink`.
- A mini program session reads the account's name, its services, its devices, its products,
  orders and bills, and changes its display name. It buys plans, upgrades, seats and codes,
  starts trials, manages auto-renewal, redeems codes, pays bills (or has them charged
  automatically), sends store receipts, joins or leaves an organization (and, as its payer,
  manages its members and seats), and asks for the account's deletion; with a fresh sign-in code of the account's WeChat it stops remote access
  for a device, revokes it, or unbinds the WeChat. It never reaches files, WebDAV, S3 or the
  pages of the server.
- With `[wechat.templates]` the server sends the bound WeChat subscription messages: a device
  added to the account, devices revoked, services turned on. The mini program asks the user to
  accept them and reports what was accepted
  ([Subscription messages](#subscription-messages-get-and-post-subscriptions)).
- Without `[wechat]` every path below `/gono/v1/wechat/` answers
  `404 {"error":"not_found"}`, and the account page says that the server does not offer a mini
  program.

## The flow

1. **The QR code.** On the account page the user asks for a QR code, confirming with the web
   login password. It carries the link `{qr_url_prefix}bind/<ticket>` (for example
   `https://cloud.example.com/q/bind/Xq3MZb7RkT0aVd9LpW2sYc`), is valid for 10 minutes and once,
   and a new one ends the previous one. The page shows when it expires.
2. **Scanning.** The user scans it with WeChat's Scan on the phone. The rule
   "扫普通链接二维码打开小程序" of the mini program's console (see [Deployment](#deployment))
   opens the mini program with the link, URL-encoded, in the `q` parameter of the page's
   `onLoad(query)`: `decodeURIComponent(query.q)`. The mini program takes the ticket from it
   ([The links](#the-links)). The mini program's own scanner reads the same link
   ([The in-app scanner](#the-in-app-scanner)).
3. **Signing in.** The mini program calls `wx.login()` and sends the code to
   `POST /gono/v1/wechat/session` with the scene and the platform. The server asks WeChat whose
   code it is (`jscode2session`):
   - the WeChat is bound to an account: the answer is a session. The mini program was opened to
     bind, so it tells the user that this WeChat is bound to `account.username` already; to
     bind it to another account, the user unbinds it on that account's page first. The ticket
     stays unused.
   - the WeChat is bound to no account: the answer is a signup token, valid for 10 minutes.
4. **Binding.** `POST /gono/v1/wechat/bind/preview` with the signup token and the ticket names
   the ticket's account, so that the mini program can show it and ask "bind to this account?"
   (a QR code someone else sent the user would name someone else's account). It uses nothing
   up. On the user's yes, `POST /gono/v1/wechat/bind` with the same body binds the WeChat to the
   ticket's account and answers with a session. The ticket is used up.
5. **Using the session.** The mini program keeps the session (`wx.setStorageSync`) and sends it
   as `Authorization: Bearer <session>` to `GET /gono/v1/wechat/account`; `POST
   /gono/v1/wechat/logout` ends it.

The page that made the QR code shows "Bound since ..." once the user reloads it.

## Conventions

- **Base URL.** The endpoints are below `/gono/v1/wechat/` on the host the mini program is
  configured for: `server.base_url`'s host, or another host name that the operator forwards to
  the server ([Deployment](#deployment)); so are the receipts of store channels,
  `/gono/v1/payments/<channel>/receipts` ([Store receipts](#store-receipts)). HTTPS only.
- **Methods** are GET and POST only: `wx.request` has no PATCH.
- **Requests** with a body send JSON (`Content-Type: application/json`, what `wx.request`
  sends by default) of at most 4096 bytes (a store receipt: what its channel expects, up to
  64 KiB). Unknown fields are ignored. A body that is not JSON,
  lacks a field, has a field of the wrong type or is larger answers `bad_request`.
- **Answers** are JSON (`application/json; charset=utf-8`, `Cache-Control: no-store`), except
  the `204 No Content` of `logout`, the actions on devices, `unbind`, `account/delete` and
  `deny`. An error is `{"error": "<code>"}` with the status of
  [Errors](#errors). `wx.request` calls `success` for every status: read `statusCode` and
  `data.error`.
- **Times** (`expires_at`) are UNIX seconds.
- **Tokens.** Sessions and signup tokens are 43 characters of `[A-Za-z0-9]`, tickets 22. They
  are secrets: keep them out of logs, analytics, URLs and shared pages. Only their SHA-256
  digests are stored on the server; it never logs them, nor codes or openids.
- **Compatibility.** Within `/gono/v1/` answers may gain fields and new error codes may appear.
  Ignore fields you do not know, and treat an unknown error code like `unavailable` when its
  status is `5xx`, as a refusal otherwise.

## Scenes and platforms

The calls take the scene and the platform of the mini program. Every call that signs in or
acts needs WeChat on a phone; `bind` (and `scan`, `confirm`, `deny`) also needs the mini program
to have been opened by scanning a code:

| Field | Accepted | Refused with |
|---|---|---|
| `platform`, from `wx.getDeviceInfo().platform` (`wx.getSystemInfoSync().platform` before base library 2.20.1) | `ios`, `android`, `ohos` | `desktop_client`: `windows`, `mac`, `ohos_pc`, `devtools` and every other value |
| `scene`, from `wx.getEnterOptionsSync().scene`, checked by `bind`, `bind/preview`, `scan`, `confirm` and `deny` only, and not with `"source": "scan_code"` | `1011` (a QR code scanned with Scan), `1047` (a mini program code scanned with Scan) | `wrong_scene`: `1012` and `1048` (a code recognized in an image by a long press), `1013` and `1049` (a code picked from the album), `1007` and `1008` (a shared card in a chat), `1001` (the chat list), ... and every other value |

| Call | Platform | Scene |
|---|---|---|
| `session`, `signup` | a phone | any (still sent) |
| `bind`, `bind/preview`, `scan`, `confirm`, `deny` | a phone | `1011` or `1047`, or any with `"source": "scan_code"` |
| `account/delete`, `account/restore` | a phone | none sent |
| `account` (GET and POST), `logout`, `flow` | none | none |

The platform is checked first: a desktop client gets `desktop_client` whatever its scene.

Binding gives a WeChat user the account in the mini program, and with it the right to confirm
sign-ins on the web, so a QR code or a link that was forwarded, photographed or opened on a
desktop must not bind: someone who receives a screenshot of the code in a chat would otherwise
get the account. Scanning with the phone's camera is what the person in front of the account
page does.

Signing in with a WeChat that is bound already carries no such risk: that WeChat is the
account's. So `session` takes every scene, and a user whose session ended (after logging out,
after 30 days, on a new phone) signs in again from the chat list or wherever the mini program
was opened. A WeChat bound to no account gets a signup token from any scene too; it binds
nothing without a ticket and `bind`'s scene rule. `signup` takes every scene like `session`:
it makes a new account for the WeChat that asks, not someone else's. The phone rule stays for
all of them, so WeChat on a desktop signs in to nothing.

**This is a safeguard, not proof.** The scene and the platform come from the mini program;
the server cannot check them, and a modified client can send any value. They stop mistakes and
lures, not a determined attacker: the ticket (10 minutes, once, shown only to whoever confirmed
being the account's user, with its password) is what protects the account.

Use `wx.getEnterOptionsSync()`, not `wx.getLaunchOptionsSync()`: when the mini program was in
the background and is opened again by scanning, only the former reports the scan. The account
page shows an ordinary QR code, which scans as `1011`; `1047` is accepted for mini program codes,
which the server does not make today. WeChat's developer tools report `devtools`, which is
refused: try binding on a phone (preview or a development version).

`account` and `logout` have neither rule: a mini program opened from the chat list keeps using
the session it holds.

### The in-app scanner

The mini program may offer a button that scans the code itself, so that a user who opened it
from the chat list need not leave it for WeChat's Scan. Its scene then says how the mini program
was opened (`1001`, say), not that a code was scanned, so `bind`, `scan`, `confirm` and `deny`
take an optional `"source"`:

- `"enter"`, the default: the code came with how the mini program was opened, and the scene is
  checked.
- `"scan_code"`: the mini program read the code with its own scanner, and the scene is not
  checked. The platform still is.
- Any other value answers `bad_request`.

The only correct use is
`wx.scanCode({onlyFromCamera: true, scanType: ["qrCode"]})`: the camera only, no album, and no
code recognized in an image, which is the protection of scene `1011`. Send `scan_code` for its
result and for nothing else. Like the scene, `source` is the mini program's own claim: a
safeguard against mistakes and lures, not proof.

## Endpoints

### `POST /gono/v1/wechat/session`

Signs the mini program in with a code of `wx.login()`. No authentication.

```json
{ "code": "0e3Kq0Ga1ZxPlq0LrQIa1HxGWQ0Kq0Gq", "scene": 1011, "platform": "ios" }
```

- `code`: the code of `wx.login()`, 1 to 256 visible ASCII characters. A code works once.
- `scene`, `platform`: see [Scenes and platforms](#scenes-and-platforms). Every scene is
  accepted; the platform must be a phone's.

`200`, when the WeChat is bound to an enabled account:

```json
{
  "session": "Vb0YpTtq3mJw1f8RkzQe2cXnL5uA9sHdG7oKiE4rM6N",
  "expires_at": 1768000000,
  "account": {
    "username": "alice",
    "display_name": "Alice Example",
    "services": { "files": true, "webdav": true, "s3": false, "direct": true, "relay": false },
    "offered": { "files": true, "webdav": true, "s3": false, "direct": true, "relay": true },
    "wechat": { "bound_at": 1765000000 },
    "has_password": true,
    "can_delete": false,
    "can_change_username": false
  }
}
```

`account` is what [`GET account`](#get-gonov1wechataccount) answers.

`200`, when the WeChat is bound to no account:

```json
{
  "signup_token": "hP2sWm9QbX4tLc7yRk1vZe8nJd3oFa6uGi0TqY5rBwE",
  "expires_at": 1765408600,
  "signup": false
}
```

- `signup` is always there: `true` when the server lets the mini program create an account for
  this WeChat (`[wechat] allow_signup`,
  [below](#accounts-made-in-the-mini-program-signup-post-account-accountdelete-accountrestore)).
- The signup token is valid for 10 minutes and names the WeChat that signed in. A new one for
  the same WeChat ends the earlier one; binding uses it up.
- Errors: `bad_request`, `desktop_client`, `code_invalid` (WeChat's 40029 or 40163: invalid,
  expired or used; call `wx.login()` again), `risky_user` (WeChat's 40226), `account_disabled`
  (the WeChat's account is disabled), `deletion_pending`, `rate_limited`, `unavailable`. Never
  `wrong_scene`.

### `POST /gono/v1/wechat/bind`

Binds the WeChat of a signup token to the account of a ticket. No authentication.

```json
{
  "signup_token": "hP2sWm9QbX4tLc7yRk1vZe8nJd3oFa6uGi0TqY5rBwE",
  "ticket": "Xq3MZb7RkT0aVd9LpW2sYc",
  "scene": 1011,
  "platform": "ios"
}
```

- `scene`, `platform`: see [Scenes and platforms](#scenes-and-platforms); binding needs a scan.
- `source` (optional): `"scan_code"` when the mini program's own scanner read the code, which
  replaces the scene test ([The in-app scanner](#the-in-app-scanner)); `"enter"` by default.

`200`: as a bound `session`, `{"session", "expires_at", "account"}`. The binding is recorded
in the account's audit log (`identity.bound` with `how: "mini_program"` and the AppID, never the
openid).

The signup token is checked first, then the ticket:

| Error | When | Afterwards |
|---|---|---|
| `session_expired` | The signup token is unknown, expired, used, of another AppID, or replaced by a newer one. | Sign in again (`session` with a new code); the ticket is untouched. |
| `ticket_expired` | The ticket is unknown, expired, used, or replaced by a newer QR code. | Ask the user for a new QR code; the signup token stays valid. |
| `account_disabled` | The ticket's account is disabled. | Both stay. |
| `account_exists` | The WeChat was bound to another account in the meantime. | The signup token has ended; the ticket stays valid for another WeChat. |
| `bind_failed` | The ticket's account got another WeChat of this AppID in the meantime. | The ticket has ended; the signup token stays valid. |

Also `bad_request` (a malformed token or ticket among them), `desktop_client`, `wrong_scene`,
`rate_limited` and `unavailable`.

### `POST /gono/v1/wechat/bind/preview`

The account a binding would bind to, before binding. No authentication. The body is `bind`'s,
`source` included.

`200`:

```json
{
  "account": { "username": "alice", "display_name": "Alice Example" },
  "expires_at": 1765408600
}
```

- `account` is the ticket's account; `expires_at` is when the ticket (the QR code) ends, which
  the confirmation can show.
- It checks what `bind` checks, in `bind`'s order, and refuses with `bind`'s errors, but it
  changes nothing and uses nothing up: after `account_exists` the signup token still stands,
  after `bind_failed` the ticket does, and after a `200` both do. A `bind` that follows can
  still be refused, if something changed in between.
- A refusal takes a token of the client's bucket, as in `bind`. Whoever holds the ticket learns
  the account's name, as they would by binding with it.

### `GET /gono/v1/wechat/account`

The session's account. `Authorization: Bearer <session>`.

`200`:

```json
{
  "username": "alice",
  "display_name": "Alice Example",
  "services": { "files": true, "webdav": true, "s3": false, "direct": true, "relay": false },
  "offered": { "files": true, "webdav": true, "s3": false, "direct": true, "relay": true },
  "wechat": { "bound_at": 1765000000 },
  "has_password": true,
  "can_delete": false,
  "can_change_username": false,
  "products": [
    {
      "product": "example-app",
      "name": "示例应用",
      "entitlement": {
        "plan": "basic-month", "tier": "basic", "paid_until": 1830297600, "active": true,
        "plan_name": "按月"
      },
      "seats": { "taken": 2, "limit": 5 }
    }
  ],
  "granted": [
    { "service": "files", "product": "my-plus", "name": "我的会员", "tier": "member", "ends_at": 1830297600 }
  ],
  "storage": {
    "used": 5473566720, "files": 5368709120, "uploads": 104857600, "quota": 53687091200,
    "source": { "kind": "tier", "product": "my-drive", "tier": "s50" },
    "read_only": false, "grace": null
  }
}
```

- `username` is the login name; `display_name` what clients show. `services` are the
  services the account may use now (`files`: the web file UI, `webdav`: WebDAV and the
  Nextcloud clients, `s3`: the S3 API, `direct`: remote access for devices, `relay`: the relay at
  the full rate), whether or not this server offers each: those an admin switched on, those an
  entitlement grants now (`granted`), and those funded metered usage grants.
- `offered` says, for the same five, whether this server offers the service at all, as the
  account page shows it: `files` while the web file UI is on, `webdav` always, `s3` while the
  S3 API is configured, `direct` and `relay` while remote access is. An account can use a
  service only when both are `true`; show "本服务器未提供" (this server does not offer it) when
  `offered` is `false`, whatever the switch. `offered.relay` and `services.relay` mean the
  full rate: with `direct` but not `relay`, the relay still helps devices connect, at a low
  rate.
- `wechat.bound_at` is when this WeChat was bound to the account (UNIX seconds); for an account
  made by a sign-up in the mini program, when it was made. Unbinding and binding again starts it
  anew.
- `has_password` says whether the account has a web login password.
- `can_delete` says whether the account may ask for its deletion (`account/delete`): it was made
  by a sign-up (WeChat, Google, GitHub), with or without a password, or it has no password; and
  it is no admin. Offer 注销账号 only then.
- `can_change_username` says whether `POST account {"username"}` can still change the username:
  the account was made by a sign-up and no app password or device uses it yet. Offer 修改用户名
  only then.
- `products` summarizes each licence-only product (`docs/account-api.md`), by slug: `name` in
  Chinese (the configuration's `name_zh`, else its `name`), `entitlement` (`null` if the account
  never had one) and `seats` (`taken`: devices holding a licence that has not expired). In
  `entitlement`, `plan` is a plan ID of the server's configuration
  (`[products.<slug>.plans.<id>]`) and `tier` its tier; `plan_name` is the plan's name for
  people, in Chinese: the configuration's, or one made from its length, such as "按月" or
  "7 天" (the ID itself once the configuration no longer names the plan); `active` is true
  while `paid_until` and the server's grace period have not passed. `tier_until`, `next_tier`
  and `trial` in `entitlement`, and `extra` and `extra_until` in `seats` (the add-on seats),
  are as in [account-api.md](account-api.md) 2.1, left out when they do not apply; so are
  `perpetual` and `updates_until` (a perpetual licence, which stays `active` after its update
  period: show "永久许可，更新期至 …"; `plan_name` of a perpetual plan without a name of its own
  is "永久许可") and `services` (what the entitlement grants now). `organization` names the
  organization whose seat the account holds the product through ("由组织 … 提供",
  [Organizations](#organizations-organization)); it is left out for the account's own
  entitlement. It lists every product the
  configuration declares with `class = "licence-only"`, whether the account has an entitlement
  or not; [Products](#get-gonov1wechatproductsproduct) has the devices. `POST account` answers
  it too; the `account` of the answers that hand over a session (`session`, `bind`, `signup`,
  `account/restore`) leaves it out.
- `granted` lists the services entitlements grant the account now, one entry per service and
  product: `service`, the `product` and its `name` in Chinese, the `tier` that runs and
  `ends_at`, when the stretch of time that grants it ends (UNIX seconds). Show it beside each
  service, for example "由我的会员提供，至 2028-01-01". A service an admin switched on as well
  stays open after `ends_at`. Like `products`, the answers that hand over a session leave it
  out; servers before 3.4 too.
- `storage` is what the account stores of its storage quota (`docs/deployment.md`, "Quotas"),
  in bytes: `used` is `files` plus `uploads` (its unfinished uploads, counted while it has a
  quota). `quota` is `null` when it is unlimited; `source` says where it comes from: `admin`
  (one an admin gave the account), `tier` (the largest of the tiers it runs, with `product`
  and `tier`), `default` (the server's), `null` when unlimited. `read_only` is `true` while it
  is over its quota: it can still read, move and delete, but store nothing. `grace` is its
  grace period, `null` without one: `reason` `quota` (over its quota), `service` (its file
  services lapsed while it stores files) or `unfunded` (its metered file services closed: its
  credits are spent or a bill is overdue), `since` and `ends_at` (UNIX seconds), and `ended`,
  after which its files may be deleted. Show it as the account page does, for example
  "已用 5.1 GB，共 50 GB", and while `grace` is set, that the account should renew or delete
  files before `ends_at`. Like `products`, the answers that hand over a session leave it out.
- Each use extends the session ([Sessions](#sessions)).
- Errors: `not_signed_in` (no `Authorization` header, not a bearer token, or no such session:
  logged out, ended by unbinding, by disabling or deleting the account, or by a newer session),
  `session_expired` (not used for 30 days), `account_disabled`, `rate_limited`, `unavailable`.
  Both `401` answers carry `WWW-Authenticate: Bearer realm="gono"`.

### `POST /gono/v1/wechat/account`

Changes the display name, and the username of an account made by a sign-up.
`Authorization: Bearer <session>`; the session is enough, no fresh code.

```json
{ "display_name": "爱丽丝", "username": "alice2" }
```

- Either field, or both. `display_name` follows the account page's rules: trimmed, not empty, at
  most 255 characters, no control characters. Use `<input type="nickname">` so that WeChat
  offers the user's nickname and checks it.
- `username` only for an account made by a sign-up
  ([below](#accounts-made-in-the-mini-program-signup-post-account-accountdelete-accountrestore)),
  until an app password or a device signed in to it, once a day: `username_taken` (409),
  `username_locked` (409), `rate_limited` (429, `Retry-After` a day). It changes first: when it is
  refused, the display name stays as it was too.
- `200` with the account, as `GET account` answers it. `bad_request` for a body with neither
  field, or a display name or username that breaks the rules.
- Each request counts against the account's 10 actions a minute
  ([Actions on the account](#actions-on-the-account)).

### `POST /gono/v1/wechat/logout`

Ends the session. `Authorization: Bearer <session>`; a body is ignored (at most 4096 bytes).

`204 No Content`, also for a session that expired. Errors: `not_signed_in` (no such session),
`rate_limited`, `unavailable`. Forget the session in any case.

### `GET /gono/v1/wechat/devices`

The devices of the session's account. `Authorization: Bearer <session>`.

`200`:

```json
{
  "devices": [
    {
      "endpoint_id": "3f6a91c47e20d6f8…",
      "short_id": "3F6A-91C4-7E20-D6F8",
      "name": "Home PC",
      "product": "example-remote",
      "product_name": "示例远程",
      "platform": "windows",
      "platform_name": "Windows",
      "version": "1.4.0",
      "registered_at": 1763100000,
      "online": true,
      "last_seen_at": 1763200001,
      "accept_remote": true,
      "unattended": false,
      "state": "active",
      "signed_out_at": null,
      "revoked_at": null
    }
  ],
  "limit": 50
}
```

- It lists what the account page lists, in its order: the active devices, the signed-out ones
  (`state: "signed_out"`, since `signed_out_at`) and the revoked ones (`state: "revoked"`, since
  `revoked_at`), which stay as tombstones.
- Only devices of remote-access products ([connect-protocol.md](connect-protocol.md) 1.4):
  those the configuration declares remote, and any slug it does not name. A device of a
  licence-only product only holds the product's licence on the account; it is not listed here,
  and [`products/<product>`](#get-gonov1wechatproductsproduct) shows it.
- The entry is the directory entry of the remote access protocol
  ([connect-protocol.md](connect-protocol.md) 6.1) without `services`, plus `short_id` (what pages
  show of the 64 hex digits of `endpoint_id`), and `product_name` and `platform_name`, the
  readable names of the slugs `product` and `platform`: show those, so the mini program needs no
  list of products. `online` is whether the device has its control connection now;
  `last_seen_at` is `null` for a device that never connected (从未连接).
- `limit` is how many registered devices of the remote-access products an account may have, all
  together; signed-out and revoked ones do not count.
- Addresses never appear.
- On a server that registers no devices (its `server.base_url` is not HTTPS) the list is empty.
  A server without remote access (`offered.direct` is `false`) still lists the devices
  registered before it was turned off, so that a lost one can be revoked, as on the account
  page.
- Errors as `account`; a bearer token that is no session costs a token of the bucket.

### `GET /gono/v1/wechat/devices/<endpoint_id>`

One device of the session's account, by the 64 hex digits of its `endpoint_id`.
`Authorization: Bearer <session>`.

`200`: the entry of [`devices`](#get-gonov1wechatdevices), with `introduced`:

```json
{
  "endpoint_id": "3f6a91c47e20d6f8…",
  "short_id": "3F6A-91C4-7E20-D6F8",
  "name": "Home PC",
  "state": "active",
  "…": "…",
  "introduced": [
    { "endpoint_id": "9c01…", "short_id": "9C01-…", "name": "平板", "platform_name": "HarmonyOS", "…": "…" }
  ]
}
```

- `introduced` lists the devices this device vouched for when it approved them (protocol 8.4),
  that are not revoked, in the order of the approvals: the account page's revocation step lists
  the same, so that the user can revoke them along with it (protocol 9.1). Each is an entry of
  `devices`. It is empty for a device that approved none.
- A revoked device is shown too (`state: "revoked"`, `revoked_at`): the page then offers nothing.
- `not_found` for a device of another account, one that does not exist, an ID that is not 64
  lower-case hex digits, a device of a licence-only product (which this page does not show),
  and on a server that registers no devices: the answer never tells whether another account's
  device exists. Otherwise the errors of `account`.

### Actions on the account

The calls that change something on the account (`devices/<endpoint_id>/sign-out`,
`devices/<endpoint_id>/revoke`, `products/<product>/devices/<endpoint_id>/remove`, `unbind`)
take, beside the session, a JSON body with:

- `code`: a fresh code of `wx.login()`. The server exchanges it with WeChat, and it must be of
  the WeChat bound to the account, the session's: another WeChat's code, bound elsewhere or to
  nothing, answers `not_permitted`. It stands in for the second step that the account page asks
  for before the same actions. WeChat's refusals answer as in `session` (`code_invalid`,
  `risky_user`, `rate_limited`, `unavailable`); get a new code for each call.
- `platform`: a phone's ([Scenes and platforms](#scenes-and-platforms)), else
  `desktop_client`. No scene.

Each account may act 10 times a minute, beside the client's bucket: refused or not, every call
counts, and the next one answers `rate_limited` with `Retry-After`. A refusal also takes a
token of the client's bucket. The audit log names the actor `mini_program`.

### `POST /gono/v1/wechat/devices/<endpoint_id>/sign-out`

Stops remote access for a device (停止远程访问). `Authorization: Bearer <session>`, body `{"code",
"platform"}` ([Actions on the account](#actions-on-the-account)).

`204 No Content`. It does what the account page's "Stop remote access" does (protocol 9.4):

- the device's credential is deleted and its connections end; its entry stays, as
  `state: "signed_out"`, bound to the account and still revocable;
- the account's other devices forget it in their lists but keep trusting it, and the device
  can sign in to the account again later with the same key;
- unlike the account page, it does not need the account's direct connection service: taking
  access away is never refused for a switch.

A device that is signed out already answers `204` as well; a revoked one `409 device_revoked`.
`not_found` as in [`devices/<endpoint_id>`](#get-gonov1wechatdevicesendpoint_id).

### `POST /gono/v1/wechat/devices/<endpoint_id>/revoke`

Revokes a device (吊销), for one that is lost, stolen or compromised. `Authorization: Bearer
<session>`, body ([Actions on the account](#actions-on-the-account)):

```json
{
  "code": "0e3Kq0Ga1ZxPlq0LrQIa1HxGWQ0Kq0Gq",
  "platform": "ios",
  "confirm": "3f6a91c47e20d6f8…",
  "also": ["9c01…"]
}
```

- `confirm` repeats the device's full `endpoint_id`: send it once the user passed the second
  confirmation (the last 4 characters of `short_id` typed in, protocol 9.1).
- `also` (optional) names devices of the device's `introduced` that the user ticked, to revoke
  along with it.

`204 No Content`. It does what the account page's revocation does (protocol 9.2): the devices
are revoked for good (their keys can never be used on this server again, and the account's
other devices forget them, on the LAN too), their connections end, and the other devices get
`device.revoked` with `by: "mini_program"`. It needs no service, as on the account page.

Another `confirm`, or an `also` that is not among `introduced`, answers `bad_request` and revokes
nothing. A revoked device answers `409 device_revoked`, and `not_found` is as in
[`devices/<endpoint_id>`](#get-gonov1wechatdevicesendpoint_id).

### `GET /gono/v1/wechat/products/<product>`

A licence-only product of the account (`example-app`), for its page.
`Authorization: Bearer <session>`.

`200`:

```json
{
  "product": "example-app",
  "name": "示例应用",
  "entitlement": {
    "plan": "basic-month", "tier": "basic", "paid_until": 1830297600, "active": true,
    "plan_name": "按月"
  },
  "seats": { "taken": 1, "limit": 5 },
  "licences_offered": true,
  "devices": [
    {
      "endpoint_id": "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
      "short_id": "8A88-E3DD-7409-F195",
      "name": "Alice's MacBook",
      "platform": "macos",
      "platform_name": "macOS",
      "version": "1.0.0",
      "registered_at": 1764892800,
      "last_seen_at": 1764896400,
      "licensed_until": 1767484800
    }
  ]
}
```

- `product`, `name`, `entitlement` and `seats` as in `account`'s `products`.
- `devices`: the account's registered devices of the product (signed-out and revoked ones are
  left out). `licensed_until` is set while the device holds a seat: its latest licence has not
  expired. `last_seen_at` is when it last called the server, `null` if never.
- `licences_offered` is `false` when the server issues no licences (no licence key); devices
  can still sign in but get no licence.
- A product that is not licence-only (`example-remote`), or one the configuration does not name
  (`example-unlisted`), answers `404 not_found`. Other errors as in `account`.

### `POST /gono/v1/wechat/products/<product>/devices/<endpoint_id>/remove`

Removes a device of a licence-only product (移除), to free its seat. `Authorization: Bearer
<session>`, body `{"code", "platform"}` ([Actions on the account](#actions-on-the-account)).

`204 No Content`. It does what the account page's "Remove" does: the device is signed out
(its credential is deleted) and its seat is free at once. The licence it holds stays valid
until it expires (at most `licence.lifetime_days`); its next call to the server gets `401` and
it asks its user to sign in again.

`404 not_found` for a device that is not a registered device of the account and product
(another account's, signed out already, revoked), and for a product that is not licence-only.

### `POST /gono/v1/wechat/codes/redeem`

Redeems an activation code (兑换激活码) for the session's account
([account-api.md](account-api.md) 4). `Authorization: Bearer <session>`, body:

```json
{ "code": "7K3QD-M9X2P-4HTVA-0BWRE" }
```

The session alone is enough: no fresh `wx.login()` code, since a code only adds to the
account. Send the code as the user typed it: case, hyphens and white space do not matter, and
`I`, `L` and `O` count as `1`, `1` and `0`.

`200`: the code's product as `account`'s `products` shows it afterwards, and `plan`, the ID of
the plan the code granted in the server's configuration:

```json
{
  "product": "example-app",
  "name": "示例应用",
  "entitlement": {
    "plan": "pro-year", "tier": "pro", "paid_until": 1861833600, "active": true,
    "plan_name": "专业版按年"
  },
  "seats": { "taken": 1, "limit": 10 },
  "plan": "pro-year"
}
```

| Status | Body | Show |
|---|---|---|
| `404` | `{"error": "code_invalid"}` | No such code, not a code at all, or its batch is disabled: 激活码无效，请检查输入 |
| `409` | `{"error": "code_used", "by_this_account": false}` | Redeemed before by another account: 激活码已被使用 |
| `409` | `{"error": "code_used", "by_this_account": true}` | This account redeemed it already (a repeated request whose answer got lost): the plan is in `entitlement` already; read `account` or `products/<product>` again |
| `403` | `{"error": "code_refused", "reason", "message"}` | The product's plugin refused the code ([plugins.md](plugins.md)): show `message` as it is |
| `429` | `{"error": "rate_limited"}` with `Retry-After` | Too many failed codes: 尝试次数过多，请稍后再试 |

Failed codes (unknown, malformed, of a disabled batch, or used by another account) count
against the account, 10 at once and then one every 5 minutes, and against the client's address
(an IPv6 /64), 30 at once and then one a minute; the devices and the account page share these
limits. They do not take tokens of the client's bucket ([Errors](#errors)). Repeating a code the
account redeemed itself does not count. Other errors as in `account`; a body that is not
`{"code"}` or is larger than 4096 bytes answers `bad_request`. The audit log names the actor
`mini_program`.

### Buying: `prices`, `quote`, `trial`, `orders`

What the mini program shows of buying a product on sale ([account-api.md](account-api.md) 8),
and paying for it through the sale's payment channels that pay with `wx.requestPayment`
(WeChat Pay's JSAPI, [plugins.md](plugins.md#official-channels)). A payment is a single one
unless the buyer chooses auto-renewal (`renewal` below). Each call takes
`Authorization: Bearer <session>`; a product that is not on sale (not licence-only, no
`[products.<slug>.sale]`, or a server without licences) answers `404 not_found`. Amounts are in
the currency's minor unit (fen), times in UNIX seconds.

**`GET /gono/v1/wechat/products/<product>/prices?coupon=<typed>&currency=<code>`**: what the
account pays now, in `currency` if the sale has prices in it, else in the first currency a
payment channel of the sale charges (the sale's first when none does).

```json
{
  "product": "example-app",
  "currency": "CNY",
  "plans": [
    {
      "kind": "plan", "plan": "pro-year", "tier": "pro", "currency": "CNY", "quantity": 1,
      "list": 19880, "offer": 9880, "kept": null, "coupon_price": 15904, "coupon": "SPRING",
      "basis": "offer", "price": 9880, "subtotal": 9880, "credit": 0, "amount": 9880,
      "secs": 31556952, "until": 1830297600, "replaces": null, "licence_list": null,
      "perpetual": false, "renewal": false
    }
  ],
  "upgrades": [],
  "seat": null,
  "seat_month": null,
  "trial": { "plan": "trial", "days": 7 },
  "coupon_refused": null,
  "methods": [
    { "pay": "wechat-pay:jsapi", "channel": "wechat-pay", "method": "jsapi", "label": "微信支付" }
  ]
}
```

- Each quote: `list` is the list price of one; `offer`, `kept` and `coupon_price` the other
  prices of one, where they apply; `basis` says which is paid (`list`, `offer`, `kept`,
  `coupon`; never two at once) and `coupon` is set only when the coupon is used; `subtotal` is
  the price times the quantity, `credit` what an upgrade's lower tier is worth, `amount` what is
  paid; `secs` is the time it adds and `until` the end of the tier it buys if bought now.
  `replaces` (upgrades only) is the tier the upgrade replaces. `licence_list` is set on an
  upgrade of a perpetual licence: the list price of the lower licence's plan, which `list` (the
  higher plan's list price less it, never below 0) takes off; show "补差价 ¥200（已抵扣现有许可
  ¥198）". Its `credit` is 0, and `updates_until` (the same as `until`) is when the new
  licence's updates end.
  `perpetual` is `true` for a perpetual plan, a licence for good with months of updates (show
  "永久使用，含 12 个月更新"), and `renewal` is `true` when the account already holds that
  licence: buying it renews the updates, at the sale's renewal price (show "续期更新"). A
  perpetual plan's quote has `updates_until`: when its updates end if it is bought now (a
  renewal adds to the update time left); show it as "更新期至 …", never as a date the licence
  is valid until, since the licence does not end.
- `upgrades`: a quote (`kind` `upgrade`) of each plan of a higher tier, while the account has
  time of a lower one; of each perpetual plan of a higher tier, while it holds a perpetual
  licence of a lower one. `seat`: one add-on seat (`kind` `seats`) until the current tier ends,
  `seat_month` its price per month, while the tier sells seats. `trial`: the free trial on
  offer (`plan`, `days`), `null` once the account had it.
- `methods`: the ways to pay in the mini program, in the order of the sale's channels; `pay`
  is what `orders` takes. Empty when no channel of the sale pays in the mini program: then
  the product can be bought on the web only.
- `coupon_refused`: why the coupon typed applies to no plan: `coupon_unknown`,
  `coupon_disabled`, `coupon_not_yet`, `coupon_ended`, `coupon_not_for_plan`,
  `coupon_not_for_currency`, `coupon_not_for_kind`, `coupon_used_up`,
  `coupon_used_by_account`. `null` while it applies, or when it applies but gives no lower
  price.

**`GET /gono/v1/wechat/products/<product>/quote?kind=&plan=&quantity=&currency=&coupon=`**: one
quote as above. `kind` is `plan`, `upgrade`, `seats` (`quantity` seats) or `codes`
(`quantity` codes of `plan` to give, at most 100); `currency` defaults as in `prices`.
`409` with the reason: `not_sold` (no price for that plan or currency, a trial plan),
`nothing_to_upgrade` (no time of a lower tier), `perpetual` (an upgrade to a perpetual plan
without a perpetual licence of a lower tier: a subscription gives no credit toward one),
`no_seats` (no time, or the tier sells no seats), `bad_quantity`, or one of the coupon codes
above. `400 bad_kind` for another `kind`.

**`POST /gono/v1/wechat/products/<product>/trial`** `{"plan", "organization"}`: starts the
free trial, once per account and product (with `"organization": true`, once per organization
and product, for the organization the account pays for; `403 not_payer` for an account that
pays for none). `200` with the product's summary afterwards, as `products` of
[`GET account`](#get-gonov1wechataccount) lists it (`entitlement.trial` is `true`);
`409 trial_used` once the account had it; `404 no_trial` for a plan that is not a trial on
offer; `403 {"error": "refused", "reason", "message"}` when the product's plugin refuses it
(show `message` as it is). The session alone is enough, as for `codes/redeem`.

**`POST /gono/v1/wechat/products/<product>/orders`**
`{"kind", "plan", "quantity", "currency", "coupon", "pay"}`: places an order at its quote (as
`quote` gives it) and starts paying it. `pay` is a `methods[].pay`, or `free` for an order that
costs nothing (a coupon or an upgrade's credit covers it); `quantity` defaults to 1 and
`currency` as in `prices`. `201`:

```json
{
  "order": { "id": 43, "number": "G43K7PX2M9Q", "status": "pending", "amount": 9880, "...": "..." },
  "payment": {
    "timeStamp": "1796428800", "nonceStr": "...", "package": "prepay_id=wx...",
    "signType": "RSA", "paySign": "..."
  }
}
```

Pass `payment` to `wx.requestPayment` as it is. Its success means only that the user paid:
the order is paid when the channel tells the server, so call `orders/<id>/check` afterwards
(and again after a few seconds while it says `pending`). An order that costs nothing comes back
`paid` with `payment` `null`, whatever `pay` named. `409` with the reason: one of `quote`'s,
`no_method` (`pay` is no method of the mini program), `not_free` (`free` for an order that
costs money), or `channel_refused` with the channel's `message`; `400 bad_pay` for a `pay` of
the wrong form; `503 channel_unavailable` when the channel cannot be reached. An order the
channel refused is closed at once.

**`POST /gono/v1/wechat/orders/<id>/pay`**: `{"order", "payment"}` again, for an order still
waiting for its payment (after the user cancelled `wx.requestPayment`, say). `409 not_pending`
once it is paid, closed or past its 30 minutes.

**`POST /gono/v1/wechat/orders/<id>/check`**: asks the channel where the order stands and
answers the order afterwards (`status` `paid` once the channel has the payment).

**`POST /gono/v1/wechat/orders/<id>/cancel`**: closes a waiting order at its channel and here
and answers the order (`closed`); an order that does not wait is answered as it is. `409
not_closed` when the channel did not close it: it may have the payment, so `check` it.

**`GET /gono/v1/wechat/orders`**: `{"orders": [...]}`, the account's orders, newest first:

```json
{
  "id": 42, "number": "G42M3QX7HT2", "product": "example-app", "kind": "codes",
  "plan": "pro-year", "quantity": 2, "channel": "wechat-pay", "pay_method": "jsapi",
  "amount": 39760, "list_amount": 39760, "price": 39760, "credit": 0, "currency": "CNY",
  "coupon": null, "ends_at": null, "status": "paid", "expires_at": 1796430600,
  "created_at": 1796428800, "updated_at": 1796428860
}
```

`status` is `pending`, `paid`, `refunded` (in full) or `closed` (not paid); `expires_at` is when
a pending order closes, `pay_method` the channel's method it is paid with.
**`GET /gono/v1/wechat/orders/<id>`** is one of them with `refunds` (`amount`, `effect`:
`full`, `keep` or `shrink`, `created_at`) and, for codes bought to give, `codes` (`code`,
`redeemed_at`) and `codes_disabled` (a refund disabled the unredeemed ones). Another account's
order is `404 not_found`, but for the payer of an organization, which reads, pays and checks
the organization's orders as its own.

**For an organization.** The payer of an organization buys for it with `organization=true` on
`prices` and `quote` and `"organization": true` in the body of `orders`, `trial` and
`renewal`: the quotes are the organization's (its plans, upgrades and add-on seats, whose
seats count members, and its trial, once per organization and product), and the order is the
organization's ([Organizations](#organizations-organization)). Only products with
`organizations = true` are sold to an organization, and neither codes to give nor credits:
`409 not_for_organizations` otherwise. `403 not_payer` for an account that pays for no
organization.

### Auto-renewal: `renewal`, `renewal/check`, `renewal/cancel`, `renewal/accept`

Where a channel of the sale signs mandates (WeChat Pay's 委托代扣,
[plugins.md](plugins.md#auto-renewal-委托代扣)), a plan can be bought with auto-renewal: the
first period is paid now, and the channel charges each later period
([deployment.md](deployment.md#auto-renewal)). Before the user starts it, the mini program
must show what the checkout page of the web shows: the first charge (now, for which plan), the
price of each later period and around when the next charge is, the channel, that a higher
price is charged only after the user accepts it, that the user can cancel at any time in the
mini program or on the account page with the time paid kept, and the refund rules, with a box
to tick, unticked, to agree. Each call takes the session.

With `organization=true` on `GET` (`"organization": true` in the body of `POST`), the payer
reads and signs the auto-renewal of the organization it pays for; `check`, `cancel` and
`accept` take the organization's mandates as the payer's own. An organization's price of a
period includes the add-on seats it holds then, and the charge renews them with the plan, so
more seats make a higher price that waits for consent. Say so before the payer agrees, and
that auto-renewal ends when someone else becomes the payer.

**`GET /gono/v1/wechat/products/<product>/renewal?currency=&organization=`**:

```json
{
  "renewal": null,
  "channels": [{ "channel": "wechat-pay", "label": "微信支付" }],
  "currency": "CNY",
  "trial": { "plan": "try-pro", "converts_to": "pro-month", "days": 14, "price": 3000 }
}
```

`channels`: the channels that sign mandates in `currency`; empty: auto-renewal is not
offered. `trial`: the trial that needs auto-renewal, with the plan it converts to and that
plan's price per period, `null` once the account had a trial. `renewal`: the account's live
auto-renewal of the product, or `null`:

```json
{
  "id": 7, "number": "M7ABCDEFGH", "kind": "plan", "product": "example-app", "plan": "month",
  "channel": "wechat-pay", "state": "active", "price": 1000, "new_price": null,
  "currency": "CNY", "trial": null, "paid_until": 1799107200, "created_at": 1796428800,
  "signed_at": 1796428860, "ended_at": null, "end_reason": null
}
```

`state` is `pending` (waiting for the user's signature), `active`, or `awaiting_consent` (the
price went up to `new_price`: nothing is charged until the user accepts; without that the
subscription ends at `paid_until`). An upgrade moves auto-renewal of a lower plan to the
upgrade's plan: `plan` changes, and a higher price of that plan waits for consent the same
way, with the `renewal_price` message; otherwise it renews at its price, with the
`renewal_changed` message. A full refund of the upgrade moves it back to the plan and price
before, with `renewal_changed` too.

**`POST /gono/v1/wechat/products/<product>/renewal`**
`{"plan", "currency", "coupon", "channel", "trial", "organization", "agree"}`: once the user
ticked the box under the terms above (`"agree": true`), starts auto-renewal of `plan` through
`channel`. The first period is ordered at its quote (`coupon` counts for it only) and paid
while signing; with `trial` (the trial's plan, `plan` the plan it converts to) nothing is paid
and signing starts the trial. `201 {"renewal", "order", "call"}`: `order` the first period's
(`null` for a trial), `call` what the channel asks the mini program to do, one key:
`{"requestPayment": {...}}` (pass it to `wx.requestPayment`, which pays and signs at once) or
`{"navigateToMiniProgram": {...}}` (pass it to `wx.navigateToMiniProgram`, WeChat's signing
mini program). Then call `renewal/check` (and `orders/<id>/check` for the order) until it is
`active`. `409` with `agree` (not agreed), `renewing` (on already), `free_first` (the first period costs nothing:
buy it once instead), `trial_used`, `no_trial`, or a checkout's refusals; `403 refused` (the
product's plugin), `403 not_payer` (`organization` for an account that pays for none), `503
channel_unavailable`.

**`POST .../renewal/check`** `{"mandate"}`: asks the channel whether the user signed:
`{"renewal"}` afterwards (`null` when it ended during the call, unsigned within a day).
**`POST .../renewal/cancel`** `{"mandate"}`: cancels at once, at the channel too: `{"renewal":
null}`; the time paid stays, a trial it started ends.
**`POST .../renewal/accept`** `{"mandate"}`: accepts `new_price`: `{"renewal"}`, active at that
price; `409 not_awaiting` when it does not wait. For all three, another account's mandate, or
one that had ended before the call, is `404 not_found`.

The server mails the account (with an address) before each renewal, when a charge fails, when
the price goes up, and when auto-renewal ends; with the renewal templates it also sends the
WeChat that accepted them a subscription message of each
([Subscription messages](#subscription-messages-get-and-post-subscriptions)): ask for them
when the user turns auto-renewal on.

### Store receipts

A store channel of the mini program's virtual payment (a plugin with `wechat = true`,
[plugins.md](plugins.md#store-channels)) takes its receipts at
`POST /gono/v1/payments/<channel>/receipts` with `Authorization: Bearer <session>`, as
devices do with their app password ([account-api.md](account-api.md) 2.6): the body is what
the channel's plugin expects, the answer `{"purchases": [{"channel_ref", "sku", "outcome",
"order"}]}`; a receipt the plugin refuses answers `422 {"error": "refused", "reason",
"message"}` (show `message`), and the other statuses are the devices'. The plugin may sign its
calls with the session key of the account's latest sign-in in the mini program (the `wechat`
import), which the server keeps, sealed, only while such a channel is configured.

### What a deletion ends: `account/deletion`

**`GET /gono/v1/wechat/account/deletion`**: what deleting the account would end, for the
confirmation screen before `account/delete`:

```json
{
  "blockers": [],
  "blocking": [],
  "endings": [
    { "kind": "subscription", "product": "example-app", "paid_until": 1830297600 },
    { "kind": "kept_prices", "product": "example-app", "count": 1 },
    { "kind": "unredeemed_codes", "product": "example-app", "count": 2 },
    { "kind": "auto_renewal", "product": "example-app", "channel": "wechat-pay" },
    { "kind": "records", "orders": 3, "years": 10 }
  ]
}
```

`subscription`: time paid and not used, which ends without a refund; `kept_prices`: offer
prices the account keeps, which are lost; `unredeemed_codes`: codes it bought to give, which
stay valid; `auto_renewal`: an auto-renewal, which the deletion cancels at its channel too;
`automatic_bills` (`product`, `channel`): automatic payment of a product's bills, cancelled
the same way; `records`: its orders, kept without the account for `years`; `credits`: prepaid
credits of a product with meters (`product`, `amount`, `currency`), forfeited;
`unbilled_usage`: usage of a product this month not billed yet (`product`, `amount`,
`currency`), not charged; each product with meters has its own. `blockers` lists the codes of what refuses the deletion
until it is dealt with, and `blocking` the same with their details: `unpaid_bill` (`number`,
`amount`, `currency`), a bill to pay first (below); `pays_for_organization` (`organization`,
its name), the account pays for an organization, which it hands over or dissolves on the
account page first. While they are not empty, `account/delete` answers `409 deletion_blocked`.

### Billing: `billing`, `bills`

While the server meters usage (`docs/deployment.md`, "Metered usage"), the mini program shows
the account's credits, usage, bills and ledger, and pays bills, of each product with meters:
each is paid for on its own. Credits are bought as the plans of the product with
`credits = true`, through `prices` and `orders` above.

**`GET /gono/v1/wechat/billing`** (`?product=<slug>`, the first product with meters by default;
`?before=<entry id>` for older entries):

```json
{
  "product": "my-cloud",
  "products": [ { "slug": "my-cloud", "name": "我的云" } ],
  "account": { "currency": "CNY", "balance": 4040, "postpaid": false, "cap": null,
               "limited": null, "low": false },
  "month": { "start": 1796054400, "end": 1798732800 },
  "usage": [
    { "meter": "relay_bytes", "used": 12000000000, "included": 0, "amount": 960,
      "currency": "CNY", "unit": "1 GB", "price": 80 }
  ],
  "bills": [],
  "entries": [
    { "id": 7, "kind": "usage", "amount": -960, "currency": "CNY", "balance": 4040,
      "order": null, "note": null, "at": 1796432400 },
    { "id": 6, "kind": "top_up", "amount": 5000, "currency": "CNY", "balance": 5000,
      "order": 42, "note": null, "at": 1796428860 }
  ],
  "more": false
}
```

`product` is the product shown; `products` lists every product with meters, to switch between
with `?product=` when there are several. `account` is `null` until a first top-up of the
product or an admin opens a billing account of it. `limited` is
`credits`, `overdue` or `cap` while the product's metered services are at their free tier
(spent credits, an overdue bill, the month's cap), `low` that its credits run low. `usage` has
a row per meter the product prices, this month in the sale's time zone: `used` in the meter's
counter unit (bytes; byte-hours for `storage_gb_days`, 24 000 000 000 to a GB-day; requests),
`included` what the plan's allowance covered, `amount` what was charged, `price` the price of
a `unit` (`"1 GB-day"` for storage) in minor units.
Entries are `top_up`, `usage`, `adjustment` (an admin's, with its `note`), `refund` or
`forfeit`, latest first; `more` says older ones exist. `404 not_found` while the server meters
nothing, or for a `product` without meters.

**`GET /gono/v1/wechat/bills/<number>`**: one bill, its `lines` per meter (`meter`, `used`,
`included`, `amount`), and while it is to be paid and not being charged automatically,
`methods` as `prices` has them, in the bill's currency:

```json
{
  "bill": { "number": "B3K7QXM2TPA", "product": "my-cloud",
            "period_start": 1793462400, "period_end": 1796054400,
            "amount": 960, "forgiven": 0, "currency": "CNY", "state": "issued",
            "issued_at": 1796055420, "due_at": 1796660220, "paid_at": null, "order": null },
  "lines": [ { "meter": "relay_bytes", "used": 12000000000, "included": 0, "amount": 960 } ],
  "methods": [ { "pay": "wechat-pay:jsapi", "channel": "wechat-pay", "method": "jsapi",
                 "label": "微信支付" } ],
  "collection": null
}
```

`state` is `open` (the month runs), `issued`, `overdue`, `paid` or `void`; `forgiven` what the
cap left unbilled. `collection` is how automatic payment (below) collects it: `collecting`
(being charged: no `methods`, show "正在自动扣款"), `collected` (paid by it), `failed` (the
charge failed: it is paid here), `over_cap` (above the cap: it is paid here), or `null`. **`POST /gono/v1/wechat/bills/<number>/pay`** `{"pay": "<channel>:<method>"}`
places the order that pays the bill and answers `201 {"order", "payment"}` as `orders` does;
the order's `plan` is the bill's number, and `check`, `pay` and `cancel` work on it as on any
order. `409 not_unpaid` for a bill that is not to be paid, `409 collecting` while automatic
payment charges it, `409 no_method`, `400 bad_pay`; another account's bill is `404 not_found`,
but for the payer of an organization, which reads and pays the organization's bills (from
`GET organization`).

### Automatic payment of bills: `billing/autopay`

An account postpaid for a product with meters may have each monthly bill of that product
charged as soon as it is issued, up to a cap per bill, through a channel that charges varying
amounts (WeChat Pay with a 委托代扣 template of non-fixed amounts; `docs/deployment.md`,
"Automatic payment of bills"). A bill above the cap, or one whose charge fails, is not charged
again: it is paid on its page. Two bills in a row that could not be charged end it. Each
product with meters has its own bills and its own automatic payment: `product` (`?product=`,
`"product"`) is its slug, the first product with meters by default, as on `billing`. Before
the user signs, the mini program shows `consent` with a box to tick, unticked, the channel and
the cap. Each call takes the session; with `organization=true` (`"organization": true`) the
payer reads and signs automatic payment of the organization's bills, and `check` and `cancel`
take its mandate as the payer's own.

**`GET /gono/v1/wechat/billing/autopay?product=&organization=`**:

```json
{
  "product": "example-app",
  "autopay": null,
  "postpaid": true,
  "currency": "CNY",
  "cap": 50000,
  "channels": [{ "channel": "wechat-pay", "label": "微信支付" }],
  "consent": "我同意：本账号的每张月度账单出具后，立即通过我选择的支付渠道自动扣款，……"
}
```

`postpaid`: only an account postpaid for the product signs. `cap`: its postpaid cap, the most
a cap per bill may be (`null`: none). `channels`: the channels of the product's sale that sign
it in `currency`; empty: it is not offered. `autopay`: the live mandate of the product's bills,
as `renewal` has one, with `"kind": "bills"`, `product`, `plan` `"bills"` and `price` the cap
per bill, or `null`. `404 not_found` for a product without meters, or while the server meters
nothing.

**`POST /gono/v1/wechat/billing/autopay`**
`{"product", "channel", "cap", "organization", "agree"}`: starts it for the bills of `product`
through `channel` up to `cap` (minor units; the postpaid cap when left out, which an account
postpaid without a cap must give) once the user agreed to `consent` (`"agree": true`, after
showing it with an unticked box). Nothing is paid.
`201 {"autopay", "call"}`: pass `call` (`{"navigateToMiniProgram": {...}}`) to
`wx.navigateToMiniProgram`, WeChat's signing mini program, then call `billing/autopay/check`
until it is `active`. A new try replaces one never signed. `409` with `agree` (not agreed),
`not_postpaid`, `cap` (left out without a postpaid cap, not above zero, or above the postpaid
cap), `renewing` (on already) or a checkout's refusals; `403 not_payer` (`organization` for an
account that pays for none); `503 channel_unavailable`.

**`POST .../autopay/check`** `{"mandate"}`: asks the channel whether the user signed:
`{"autopay"}` afterwards (`null` when it ended during the call, unsigned within a day).
**`POST .../autopay/cancel`** `{"mandate"}`: cancels at once, at the channel too: `{"autopay":
null}`; paid bills stay paid, a bill whose charge had not started is paid on its page, and one
whose charge the channel took up waits for the channel's answer. For both, another account's
mandate, a mandate of a plan, or one that had ended (or never was signed) before the call, is
`404 not_found`.

The server mails the account when a charge fails and when automatic payment ends; the mail of
an issued bill says whether it is charged automatically.

### Organizations: `organization`

An organization (`docs/deployment.md`, "Organizations") has a name, one payer and members; the
payer buys products for it and assigns their seats to members, who then hold the product as if
it were their own. Each call takes `Authorization: Bearer <session>`; the session alone is
enough, and each change counts as an action of the account (at most 10 a minute, `429
rate_limited` beyond). Renaming the organization, handing it to another payer and dissolving it
happen on the account page (`/account/organization`) only.

**`GET /gono/v1/wechat/organization`**: the account's organization.

```json
{
  "organization": { "id": 1, "name": "Acme", "payer": true, "payer_username": "alice",
                    "payer_display_name": "Alice", "joined_at": 1796428800 },
  "seats": [ { "product": "team", "name": "团队版", "assigned_at": 1796432400 } ],
  "seat_history": [
    { "organization": 1, "organization_name": "Acme", "product": "team", "name": "团队版",
      "tier": "team", "user_id": 1, "username": "alice", "started_at": 1796432400,
      "ended_at": null, "reason": null }
  ],
  "offered": true,
  "members": [
    { "user_id": 1, "username": "alice", "display_name": "Alice", "joined_at": 1796428800,
      "payer": true, "seats": ["team"] },
    { "user_id": 2, "username": "bob", "display_name": "Bob", "joined_at": 1796430000,
      "payer": false, "seats": [] }
  ],
  "invitations": [
    { "id": 3, "code": "7KQ2-M9XA-4TPB", "link": "https://cloud.example.com/account/organization?code=7KQ2-M9XA-4TPB",
      "created_at": 1796431000, "expires_at": 1797035800, "open": true }
  ],
  "products": [
    { "product": "team", "name": "团队版",
      "entitlement": { "plan": "team-year", "tier": "team", "paid_until": 1827964800,
                       "active": true, "plan_name": "按年" },
      "active": true, "seats": 5, "member_devices": 3,
      "assigned": [ { "user_id": 1, "username": "alice", "assigned_at": 1796432400 } ] }
  ],
  "history": [
    { "organization": 1, "organization_name": "Acme", "product": "team", "name": "团队版",
      "tier": "team", "user_id": 1, "username": "alice", "started_at": 1796432400,
      "ended_at": null, "reason": null },
    { "organization": 1, "organization_name": "Acme", "product": "team", "name": "团队版",
      "tier": "team", "user_id": 2, "username": "bob", "started_at": 1796431200,
      "ended_at": 1796432000, "reason": "taken_back" }
  ],
  "account": null,
  "accounts": [],
  "bills": [],
  "orders": []
}
```

`organization` is `null` (and `seats` empty) while the account belongs to none; `offered` says
whether the server sells a product to organizations (show 加入组织 only then, or while the
account belongs to one). `payer` is whether the session's account pays. `seats` are the seats
the account holds. `seat_history` has the latest 20 periods of seats organizations gave the
account, latest first, also of organizations it left or that were dissolved (so it is there
without an organization too): `ended_at` and `reason` are `null` while a period runs, else
`reason` is `taken_back`, `left`, `removed`, `reduced` (the organization has fewer seats),
`lapsed` (its entitlement ended; the seat stays assigned, and a renewal opens a new period) or
`dissolved`; show the product's `name` and the `organization_name`. The payer's answer adds
what it manages: `members`; `invitations` waiting
(`open` is false once expired: withdraw it); `products`, each product sold to organizations
with the organization's `entitlement` (as in `products` of `GET account`, `null` before it
buys), its `seats` for members and the `assigned` ones; `history`, the latest 20 periods of the
organization's seats, as `seat_history`; `accounts`, the organization's billing accounts, one
per product with meters (`{product, currency, balance, postpaid, cap, limited}`), and
`account`, the one of the first product with meters (`null` without one); and its latest
`bills` and `orders`, as `billing` and `orders` list them, which the payer opens and pays with
`bills/<number>` and `orders/<id>`.

**`POST /gono/v1/wechat/organization/join`** `{"code"}`: joins with an invitation's code
(dashes, spaces and case do not matter) and answers as `GET organization`. `404 unknown_code`
(it takes a token of the client's bucket, as a failed sign-in does), `409 expired`, `409 used`,
`409 in_organization` (the account belongs to one already).

**`POST /gono/v1/wechat/organization/leave`**: leaves the organization and answers as `GET
organization`. Its seats go back to the organization; its devices keep their licence tokens
until they expire. `409 payer` for the payer, `409 not_member`.

The payer's calls answer `403 not_payer` for any other account:

**`POST /gono/v1/wechat/organization/invitations`**: a new invitation, for one person, valid 7
days: `201 {"invitation": {...}}` as `invitations` lists them. Share the `code` (or the
`link`, which opens the account page). `409 too_many_invitations` while 100 wait.

**`POST /gono/v1/wechat/organization/invitations/<id>/withdraw`**: withdraws one that nobody
accepted; `404 not_found` otherwise.

**`POST /gono/v1/wechat/organization/members/<user_id>/remove`**: removes a member (its seats
go back to the organization). `409 not_member`, `409 payer`.

**`POST /gono/v1/wechat/organization/seats`** `{"product", "user_id"}`: assigns a seat of the
product to a member. `409` with `not_member`, `not_for_organizations`, `not_held` (the
organization holds no entitlement of the product that runs: buy one first), `no_seat` (every
seat is assigned: buy add-on seats or free one) or `assigned`.

**`POST /gono/v1/wechat/organization/seats/remove`** `{"product", "user_id"}`: frees it; `404
not_found` when the member holds no such seat.

The answers of the changes are `GET organization`'s. Each change is in the audit log of the
accounts it touches with the actor `mini_program`.

### `POST /gono/v1/wechat/unbind`

Unbinds the session's WeChat from its account (解除绑定). `Authorization: Bearer <session>`, body
`{"code", "platform"}` ([Actions on the account](#actions-on-the-account)).

`204 No Content`. It does what "Unbind" on the account page does: the server forgets the
binding, every mini program session of this WeChat ends (on every phone, this session
included), and the audit log records `identity.unbound` with `how: "mini_program"`. Browser
sessions, app passwords, devices and two-step verification stay. The WeChat is then bound to no
account: `session` answers it with a signup token, and binding again needs a new QR code of the
account page.

`409 last_sign_in` when WeChat is the account's last way in: it has no web login password, no
email address (a mailed code signs in) and no other identity (Google, GitHub). Nothing changes;
the page says to set a password or bind another way to sign in on the web first, or to delete
the account.

### Accounts made in the mini program: `signup`, `POST account`, `account/delete`, `account/restore`

With `wechat.allow_signup` (off by default), `session` answers a WeChat bound to no account with
`"signup": true` beside its signup token, and the mini program may offer 新建账号:

- `POST /gono/v1/wechat/signup {"signup_token", "terms_version", "scene", "platform"}` creates the
  account: username `wx` and 8 random lower-case letters and digits, display name 新用户, no web
  login password, no service (an administrator turns them on), and binds the WeChat to it. The
  answer is a bound `session`'s, `{"session", "expires_at", "account"}`. `terms_version` (at most
  64 characters) names the terms the user accepted, and is required when the server has terms
  (`[sign_in] terms_url`). Errors: `signup_closed` (403) without `allow_signup`,
  `session_expired` (401) for a token that is gone, `account_exists` (409), `signup_limited`
  (429: 5 accounts a day per network, 200 for the server), and the platform rule of `session`
  (any scene).
- [`POST /gono/v1/wechat/account {"username"}`](#post-gonov1wechataccount) (Bearer) changes
  the username of an account made by a sign-up, until an app password or a device signed in to
  it (their statements name the account by its username), once a day.
- `POST /gono/v1/wechat/account/delete {"code", "platform", "confirm"}` (Bearer, a fresh code of
  the session's WeChat, `confirm` the username) asks for the deletion of an account whose
  `can_delete` is true: `204`. The account is disabled at once, its sessions end, and the server
  deletes it 7 days later (7 more while a bill issued meanwhile is unpaid). Until then `session`
  answers `409 {"error": "deletion_pending", "until"}`. `not_permitted` (403) for an account whose
  `can_delete` is false, or another WeChat's code; `409 deletion_blocked` while `account/deletion`
  lists blockers. Deleting it deletes its devices, entitlements and files (these after
  `storage.deleted_retention_days`); its audit records stay 180 days and its orders, without the
  account, `[billing] retention_years` (10 by default), as the law asks (`docs/deployment.md`,
  "Deleted accounts"). Show what `account/deletion` lists before asking to confirm.
- `POST /gono/v1/wechat/account/restore {"code", "platform"}` (no session: the code names the
  WeChat) undoes it within the 7 days and opens a session: `{"session", "expires_at",
  "account"}`; `not_pending` (409) when nothing waits.

### Subscription messages: `GET` and `POST subscriptions`

With `[wechat.templates]` the server sends one-time subscription messages
(一次性订阅消息) to the WeChat bound to an account:

| Message | Sent when | Values | Opens |
|---|---|---|---|
| `device_added` | A device of a remote-access product registers, or registers again after it signed out. | The device's name, its system, the time. | `pages/device/device?id=<endpoint_id>` |
| `device_revoked` | Devices of remote-access products of the account are revoked: one message for those revoked together. | The device's name (`<name> 等 3 台` for several), who revoked (账户页, 小程序, 管理员, 命令行), the time. | The device's page, or `pages/devices/devices` for several |
| `services_enabled` | An administrator turns services of the account on (admin UI or CLI). | The services turned on (网页文件、WebDAV, ...), the time. | `pages/home/home` |
| `renewal_reminder` | Five days before the time paid of a subscription that renews automatically ends, once per end (the renewal reminder; `renewal_price` instead while a higher price waits). | The product, the amount charged, the payment channel (微信支付, ...), the end of the time paid, the time. | `pages/product/product?product=<product>` |
| `renewal_charged` | An auto-renewal charge was paid: once per period. | The product, the amount, the new end of the time paid, the time. | The product's page |
| `renewal_failed` | An auto-renewal charge failed and is tried again. | The product, the amount, why (the channel's words, such as 余额不足), the time. | The product's page |
| `renewal_price` | The price of an auto-renewal went up and waits for the user's consent. | The product, the price, the new price, the end of the time paid (auto-renewal ends then without consent), the time. | The product's page |
| `renewal_ended` | Auto-renewal ended without the user cancelling it: charges failed, a higher price was not accepted, the plan is no longer sold, it was cancelled in WeChat, or by the operator. | The product, why (多次扣款失败, 未接受新价格, 该时长已停售, 已被取消, 已被运营方取消), the end of the time paid, the time. | The product's page |
| `renewal_changed` | Auto-renewal renews another plan without a price to accept: an upgrade moved it to the upgrade's plan, or a full refund of the upgrade moved it back. | The product, the plan it renews now, its price per period, when it is charged next, the time. | The product's page |

Each acceptance of a template lets the server send one message of it, at any later time.
WeChat does not tell the server how many the user has, so the mini program reports what the
user accepted, and the server counts: each message it sends takes one. Ask on a tap, never as a
condition (开启提醒 on the bind result, a bell on the devices tab), with the template ids
`subscriptions` lists; with 总是保持以上选择 later requests show no dialog, so asking on each
natural tap keeps a small stock.

`GET /gono/v1/wechat/subscriptions` (Bearer):

```json
{
  "messages": {
    "device_added": { "template_id": "bDmywsp2oEHjwAadTGKkUJ-eJEiMiOf7H-dZ7wjdw80", "remaining": 2 },
    "services_enabled": { "template_id": "6Wb2E0_BZ5n6V8Hf8tPeAr0P3SLSMp2nvVWKtBJYkYI", "remaining": 0 }
  }
}
```

- Only the messages that have a template on this server are listed; `{"messages": {}}` without
  `[wechat.templates]`. Pass their `template_id`s to `wx.requestSubscribeMessage({tmplIds})`.
- `remaining` is the sends the server counts for the session's WeChat. A template the operator
  replaced counts nothing: ask again.

`POST /gono/v1/wechat/subscriptions` (Bearer) reports the templates whose result in
`wx.requestSubscribeMessage`'s `success` is `accept`:

```json
{ "accepted": ["bDmywsp2oEHjwAadTGKkUJ-eJEiMiOf7H-dZ7wjdw80"] }
```

- At most 10 ids, each 1 to 128 letters, digits, `-` and `_`, else `bad_request`. Each listed
  template of a message counts one send for it (a template listed twice counts once), up to 50;
  ids of no template on this server are ignored. Do not report `reject`, `ban` or `filter`.
- The answer is `GET subscriptions`'s. The session is enough, and each request counts against
  the account's 10 actions a minute ([Actions on the account](#actions-on-the-account)).
- The counts belong to the WeChat: unbinding it forgets them.

What the messages carry: the values above and nothing else, no address, no username, no ID but
the device's or the product's slug in the page a message opens. The renewal messages open the
product's page, `pages/product/product?product=<product>` (`product` as in
[Buying](#buying-prices-quote-trial-orders)), which the mini program shows the subscription and
its auto-renewal on. Times are China Standard Time (UTC+8). Each value is
cut to what its keyword type takes (`thing` 20 characters, `phrase` 5, `character_string` and
`letter` 32). A message that cannot go out within an hour (WeChat out of reach) is dropped; when
WeChat says the user has no send left (its 43101), the server drops the message and forgets the
count of its template. The page a message opens is in the version of the mini program that
`wechat.message_state` names (`formal` by default): it must exist there, or WeChat refuses the
message.

### Signing in on the web: `scan`, `confirm`, `deny`, `flow`

With `wechat.web_sign_in`, the server's sign-in pages (`/login`, the Login Flow v2 page,
`/manage/login`) show a QR code of `{qr_url_prefix}<ticket>` ([The links](#the-links)) for the
browser that opened them, and the account page shows one to confirm it is the account's user.
The mini program's page that confirms web sign-ins takes it through these four calls; without
`web_sign_in` they answer `not_found`. No authentication: every call that acts carries a fresh
`wx.login()` code, which names the WeChat.

```mermaid
sequenceDiagram
    participant B as Browser
    participant GC as Gono Cloud
    participant MP as Mini program
    B->>GC: GET /login/wechat
    GC-->>B: QR {qr_url_prefix}<ticket>, 2 minutes, bound to this browser
    MP->>GC: POST scan {ticket, code, scene, platform}
    GC-->>MP: {kind, account, browser, expires_at}: locked to this WeChat
    MP->>GC: POST confirm {ticket, code, scene, platform}
    GC-->>MP: {enter_code: "482913", expires_at}
    Note over MP: The phone shows the digits; the user types them into the browser
    B->>GC: POST /login/wechat {code: "482913"}
    GC-->>B: signed in
    MP->>GC: GET flow?ticket= (every 2 s)
    GC-->>MP: {stage: "done"}
```

`POST /gono/v1/wechat/scan` takes `{"ticket", "code", "scene", "platform"}` and an optional
`"source": "scan_code"` for the in-app scanner ([The in-app scanner](#the-in-app-scanner)),
which skips the scene test; the platform test stays. The scene and platform rules are `bind`'s. The
WeChat of the code locks the sign-in, and the answer says what to show:

```json
{
  "kind": "web_sign_in",
  "admin": false,
  "account": { "username": "alice", "display_name": "Alice Example" },
  "browser": { "name": "Chrome · Windows", "same_network": false },
  "expires_at": 1765408720
}
```

- `kind` is `web_sign_in` (a sign-in page; `admin: true` for the admin UI's, which admits admin
  accounts only) or `reauth` (the account page confirms it is its user, with the WeChat bound to
  it). `same_network` compares the phone's network with the browser's (the /24 of an IPv4
  address, the /64 of an IPv6 one). The page states it either way: the digits are always asked.
- A WeChat bound to no account gets `"account": null` and locks nothing: show how to bind it,
  and 新建账号 when `"signup": true`; after the sign-up, `scan` again.
- Refusals: `ticket_expired` (410: unknown, ended or 2 minutes passed; the browser shows a new
  one), `ticket_taken` (409: another WeChat scanned it first), `account_disabled` (403),
  `deletion_pending` (409, with `until`), `not_permitted` (403: a non-admin account on the admin
  UI, or another account's WeChat confirming an account), and the errors of `session`.

`POST /gono/v1/wechat/confirm` takes the same body with a fresh code of the WeChat that scanned:
`200 {"enter_code": "482913", "expires_at": <unix>}`. Show the 6 digits with "不要告诉任何人，只
输入到你自己正在登录的浏览器里"; they are valid for 2 minutes and 3 tries in the browser, and a new
`confirm` replaces them. Another WeChat gets `not_permitted`.

`POST /gono/v1/wechat/deny` (same body) cancels the sign-in for "不是我" and "取消这次登录": `204`.
The browser then says that the phone cancelled it and offers a new QR code.

`GET /gono/v1/wechat/flow?ticket=<ticket>` says where the sign-in is: `200 {"stage", "expires_at"}`
with `stage` `waiting`, `scanned`, `code`, `done` (the browser signed in), `denied`, `tries` (the
digits were entered wrong 3 times) or `expired`; `ticket_expired` for an unknown ticket. Poll it
every 2 seconds on the page of the digits.

The 6 digits are what makes this safe: a QR code forwarded from someone else's browser, or
relayed by a phishing page, signs in nothing unless the digits are typed into that browser. Only
digests of the ticket, of the browser's cookie and of the digits are stored. The calls that act
are limited like `bind`.

## Errors

| Code | Status | Meaning |
|---|---|---|
| `bad_request` | 400 | The body is not the JSON the endpoint takes, or a field has the wrong form. |
| `code_invalid` | 400 | WeChat refused the code: invalid, expired or used. |
| `code_invalid` | 404 | `codes/redeem`: no such activation code, or its batch is disabled. |
| `code_used` | 409 | `codes/redeem`: the activation code was redeemed before (`by_this_account`). |
| `code_refused` | 403 | `codes/redeem`: the product's plugin refused the code (`reason`, `message`). |
| `not_signed_in` | 401 | No session, or one that does not exist (any more). |
| `session_expired` | 401 | The session was not used for 30 days; or, from `bind` and `bind/preview`, the signup token is gone. |
| `risky_user` | 403 | WeChat refuses this user as risky (its 40226). |
| `wrong_scene` | 403 | `bind`, `scan`, `confirm`, `deny`: the mini program was not opened by scanning ([Scenes and platforms](#scenes-and-platforms)). |
| `desktop_client` | 403 | The mini program runs on a desktop or in the developer tools. |
| `account_disabled` | 403 | The account is disabled. |
| `not_found` | 404 | No such endpoint or method, the server does not offer the mini program, or no such device of the account; for `renewal/...` and `billing/autopay/...`, no live mandate of the account by that id (another account's, or one that ended). |
| `not_permitted` | 403 | A web sign-in this WeChat may not confirm: of the admin UI for a non-admin account, of another account, or locked by another WeChat (`confirm`, `deny`); or an action whose fresh code is of another WeChat than the session's. |
| `device_revoked` | 409 | The device is revoked: it cannot be signed out or revoked again. |
| `last_sign_in` | 409 | `unbind`: WeChat is the account's last way in (no web login password, no email address, no other identity). |
| `account_exists` | 409 | The WeChat is bound to another account. |
| `ticket_taken` | 409 | Another WeChat scanned the sign-in's QR code first. |
| `signup_closed` | 403 | The server lets no WeChat sign up (`allow_signup` is off). |
| `username_taken` | 409 | The username is in use or retired. |
| `username_locked` | 409 | The username can no longer change: an app password or a device uses it. |
| `not_pending` | 409 | `account/restore`: the account waits for no deletion; `orders/<id>/pay`: the order waits for no payment. |
| `deletion_blocked` | 409 | `account/delete`: something refuses the deletion for now (`account/deletion` lists it). |
| `trial_used` | 409 | `products/<product>/trial` and `renewal`: the account had its free trial of the product. |
| `no_trial` | 404, 409 | `products/<product>/trial` (404) and `renewal` (409): the plan is not a free trial on offer (for `renewal`, one that needs auto-renewal). |
| `renewing`, `free_first` | 409 | `products/<product>/renewal`: the account renews the product automatically already; the first period costs nothing (a coupon), so it is bought once instead. `billing/autopay`: `renewing`, automatic payment of bills is on already. |
| `not_postpaid`, `cap` | 409 | `billing/autopay`: the account is not postpaid; the cap is left out without a postpaid cap, not above zero, or above the postpaid cap. |
| `agree` | 409 | `products/<product>/renewal`: the user did not agree to the terms of auto-renewal; `billing/autopay`: to `consent` (`agree` is not `true`). |
| `not_awaiting` | 409 | `products/<product>/renewal/accept`: the auto-renewal waits for no consent to a price. |
| `refused` | 403, 422 | `products/<product>/trial` and `products/<product>/orders` (403): the product's plugin refused it; a store receipt (422): its channel's plugin refused it (`reason`, `message`). |
| `not_sold`, `nothing_to_upgrade`, `perpetual`, `no_seats`, `bad_quantity`, `coupon_*`, `not_for_organizations` | 409 | `products/<product>/quote` and `orders`: why it cannot be bought ([Buying](#buying-prices-quote-trial-orders)); `not_for_organizations` for a purchase with `organization=true` of a product not sold to organizations, or of credits or codes. |
| `not_payer` | 403 | `organization/...`, and purchases, trials, `renewal` and `billing/autopay` with `organization=true`: the account is not the payer of an organization. |
| `holder` | 403 | `organization/...`: the account is an organization's holder. |
| `unknown_code` | 404 | `organization/join`: no such invitation code. |
| `in_organization`, `not_member`, `payer`, `expired`, `used`, `too_many_invitations`, `not_for_organizations`, `not_held`, `no_seat`, `assigned`, `unpaid_bill`, `name` | 409 | `organization/...`: why the change cannot be made ([Organizations](#organizations-organization)). |
| `bad_kind` | 400 | `products/<product>/quote` and `orders`: `kind` is none of `plan`, `upgrade`, `seats`, `codes`. |
| `bad_pay` | 400 | `products/<product>/orders`: `pay` is neither `<channel>:<method>` nor `free`. |
| `no_method`, `not_free` | 409 | `products/<product>/orders`: `pay` is no method of the mini program; `free` for an order that costs money. |
| `channel_refused` | 409 | `products/<product>/orders`, `orders/<id>/pay`: the payment channel refused, for its `message`. |
| `not_closed` | 409 | `orders/<id>/cancel`: the channel did not close the order; `check` it. |
| `not_unpaid`, `collecting` | 409 | `bills/<number>/pay`: the bill is not to be paid (open, paid or void); automatic payment charges it. |
| `other_currency` | 409 | `products/<product>/orders` of credits: the account's credits are in another currency. |
| `channel_unavailable` | 503 | The payment channel could not be reached or failed. |
| `signup_limited` | 429 | Too many accounts were made today, from this network or on the server. |
| `deletion_pending` | 409 | The account waits for its deletion (`until`). |
| `bind_failed` | 409 | The account has another WeChat of this AppID. |
| `ticket_expired` | 410 | The QR code's ticket is expired, used or replaced. |
| `rate_limited` | 429 | Too many requests; `Retry-After` says how many seconds to wait. |
| `unavailable` | 503 | WeChat could not be reached or failed, or the server's database did; `Retry-After: 30`. |

**Rate limits.** Each client address (IPv6: each `/64`) has a bucket of 20 failures that refills
by one every 10 seconds, as the server's sign-in pages do. A `session`, `bind` or `bind/preview`
that does not succeed takes one (so do the other calls that sign in or act), and while the bucket
is empty they answer `rate_limited` without doing anything. Successful ones cost nothing, so that
many users behind one address (a carrier's NAT) do not lock each other out. `account` and `logout`
take one only for a bearer token that is no session, and are refused only for those. Each account
may also act 10 times a minute ([Actions on the account](#actions-on-the-account)). When WeChat's
own limit refuses the server (its 45011), `session` answers `rate_limited` with `Retry-After: 60`.

## Sessions

- A session ends 30 days after its last use: `expires_at` of the answer that opened it is when
  it ends unless it is used, and every `account` moves the end to 30 days after that request
  (written at most once a minute).
- It ends at once when the mini program logs out, when the user unbinds the WeChat on the
  account page or in the mini program (every session of the account and AppID), when the account
  is disabled (enabling it again does not bring sessions back) or deleted.
- A WeChat has at most 5 sessions; a sixth ends the oldest.
- A session is bound to the AppID: if the operator changes `wechat.app_id`, the sessions and
  bindings of the old AppID no longer count.
- A session calls the endpoints above: it reads the account, its devices, products, orders,
  bills and organization, buys, pays and redeems, reports subscriptions, sends store receipts,
  and with a fresh code acts on the account's devices and unbinds its WeChat. It is not an app
  password: WebDAV, the Nextcloud endpoints, S3 and the pages answer it as if it were absent.

The server keeps the openid WeChat reports and the unionid when WeChat reports one. It never
sends the `session_key` of `jscode2session` to the mini program, and stores it only while a
store channel with `wechat = true` is configured, sealed, for that channel's plugin
([Store receipts](#store-receipts)); otherwise nothing here keeps or decrypts data of the mini
program.

**Phone apps of the same Open Platform account.** With `[[wechat.mobile_apps]]`, the products'
phone apps sign in with WeChat's own login while they register as devices
([connect-protocol.md](connect-protocol.md), 4.6). The server finds their user's account by the
unionid of the WeChat bound here, so WeChat must report one: the mini program is bound to the
apps' Open Platform account. The app's identity is then bound to the same account. Unbinding the
WeChat, here or on the account page, unbinds it from the apps as well.

## The links

Every QR link starts with `wechat.qr_url_prefix`, an `https://` URL ending in `/`, which is the
prefix of the rule in the mini program's console:

| Link | Use |
|---|---|
| `{qr_url_prefix}bind/<ticket>` | Binding, from the account page. |
| `{qr_url_prefix}<ticket>` | Signing in on the web, or confirming it is the account's user ([`scan`](#signing-in-on-the-web-scan-confirm-deny-flow)), with `wechat.web_sign_in`. |

Take the part after the prefix: `bind/` followed by 22 characters of `[A-Za-z0-9]` is a bind
ticket, 22 such characters alone a sign-in ticket. Tell the user that other links need a newer
version of the mini program.

The server answers every path below `/q/` with a page in English and Chinese that says to scan
the code with WeChat, for whoever opens a link in a browser; so the prefix's path is `/q/`, on
`server.base_url`'s host or on a host forwarded to the server. That page starts nothing and
uses no ticket.

## Deployment

What the operator and the mini program's developers set up together:

- **HTTPS** with a valid certificate on the host the mini program calls and on the host of
  `qr_url_prefix`.
- **The request domain.** The host the mini program sends its requests to is a "request合法域名"
  of the mini program's console (开发管理 → 开发设置 → 服务器域名): a mini program reaches only
  the host names listed there.
- **ICP filing (备案).** WeChat accepts request domains and QR link rules only for domain names
  with an ICP filing. That is why `qr_url_prefix` may have another host than `server.base_url`:
  an ICP-filed host name that the operator forwards to the server
  ([reverse-proxy.md](reverse-proxy.md#the-wechat-mini-program)).
- **The QR link rule** "扫普通链接二维码打开小程序" (开发管理 → 开发设置): its prefix is exactly
  `qr_url_prefix`, and it names the page of the mini program that binds. Before it accepts the
  rule, the console checks that the host serves its verification file at the root,
  `https://<host of qr_url_prefix>/<file name>`; the server does that for the file of
  `wechat.verify_file`, with its exact content.
- **The server's outgoing connection.** The server exchanges codes with
  `https://api.weixin.qq.com` (port 443), with the AppSecret of `wechat.secret_file`. The
  AppSecret goes to WeChat only; the mini program never needs it.
- **Subscription messages** (`[wechat.templates]`): the templates chosen in the console
  (基础功能 → 订阅消息, from the public library or applied for), each with the keywords
  [`[wechat.templates]`](deployment.md#wechat) maps the message's values to. Sending them needs
  the mini program's access token (`getStableAccessToken`): when the console has an IP whitelist
  (开发管理 → 开发设置 → IP白名单), the server's outgoing address must be on it. The pages the
  messages open exist in the mini program.
- **The Open Platform**, for the phone apps' WeChat login only: the mini program bound to the
  apps' Open Platform account, so that WeChat reports the unionid
  ([deployment.md](deployment.md#wechat)).
