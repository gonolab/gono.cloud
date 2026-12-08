# Plugins

A plugin is a WebAssembly component that the server runs in a sandbox. Two kinds exist, one
for each world of the WIT package `gono:commerce@1.0.0` (`wit/` in the repository):

- a **payment** plugin is a payment channel (`[payments.<id>]`): it starts payments, reads the
  channel's notifications, asks where an order stands, closes, refunds, and optionally checks
  store receipts and runs auto-renewals;
- a **product** plugin holds the hooks of a product (`[products.<slug>] plugin`): rules before
  a purchase, changes to grants, extra fields in licence tokens, codes of its own, events, and
  pages and API endpoints of its own.

The official channels are built into the binary (`builtin:<name>`); anything else is a file of
the operator's, pinned by its SHA-256. A plugin sees only what its imports give it: no files,
no sockets, no environment, HTTPS only to the hosts the operator allowed, and keys only by
name.

> **Status.** The commerce engine pays orders through the payment plugins of
> `[payments.<id>]`: the purchase pages and the mini program start payments, the notify route
> and the watcher take their reports, and refunds go through them
> ([deployment.md, Payments](deployment.md#payments)). Store receipts and auto-renewal (the
> `receipts` and `mandates` exports) and the product hooks (`[products.<slug>] plugin`) are
> wired in a later release; plugins with them can be written and tested now.

## Contents

- [Configuration](#configuration)
- [Official channels](#official-channels)
- [Writing a plugin in Rust](#writing-a-plugin-in-rust)
- [The WIT](#the-wit)
- [Imports and limits](#imports-and-limits)
- [The SDK](#the-sdk)
- [Testing](#testing)
- [Operating](#operating)

## Configuration

```toml
[payments.wechat-pay]
plugin = "builtin:wechat-pay"
currencies = ["CNY"]
http_hosts = ["api.mch.weixin.qq.com"]
[payments.wechat-pay.settings]          # handed to the plugin as JSON: no secrets here
mchid = "1900000000"
serial_no = "5157F09EFDC096DE15EBE81A47057A7232F1B8E1"
appid = "wx0000000000000000"
platform_key_id = "PUB_KEY_ID_0000000000000000000000000000"
[payments.wechat-pay.keys]              # files the server reads; the plugin names them
merchant = "keys/wechatpay/apiclient_key.pem"
platform = "keys/wechatpay/pub_key.pem"
api_v3 = "keys/wechatpay/api_v3.key"

[payments.huawei-iap]                   # a store channel, from a file
plugin = "plugins/huawei-iap.wasm"
plugin_sha256 = "9f2c..."               # gono-cloud plugin check prints it
http_hosts = ["orders-drcn.iap.cloud.huawei.com.cn"]
[payments.huawei-iap.skus]              # store product id -> product and plan
"example.pro.month" = { product = "example-app", plan = "month" }
```

| Field | |
| --- | --- |
| `plugin` | `builtin:<name>`, or the path of a `.wasm` file (relative to the configuration file). |
| `plugin_sha256` | Required for a file, refused for a builtin: the file's SHA-256 in hex. A file whose hash differs is not loaded, so replacing it takes a change of the configuration too. |
| `currencies` | The ISO 4217 codes the channel charges. |
| `http_hosts` | The only hosts the plugin may send requests to: `host`, or `host:port` for a port other than 443. Empty: no requests. |
| `settings` | A table handed to the plugin as JSON (`context.settings`). No secrets: anyone who can read the log of `config check` sees them. |
| `keys` | Key files by name, relative to the configuration file. The server reads them; the plugin passes the name to `crypto` and never sees the bytes. Keep them `0600` or `0640`: the server warns about files every user can read. |
| `skus` | Store channels: each store product id and the product and plan it buys. |
| `wechat` | `true` lets the plugin use the `wechat` import (the mini program's virtual payment); needs `[wechat]`. |

The id (`wechat-pay`) names the channel in URLs and orders: 1 to 32 lower-case letters, digits
and `-`, not starting with `-`. It also keeps the plugin's store apart from every other
plugin's.

Key files are PEM (private keys, public keys, certificates) or raw bytes (symmetric keys such
as HMAC or AES keys). A symmetric key file that is UTF-8 text loses one trailing line break, so
`echo secret > notify.key` gives the key `secret`.

## Official channels

Two channels are built in. Both take one-time payments in CNY and start no auto-renewal. Their
notifications come to `<base_url>/gono/v1/payments/<id>/notify`, so `[server] base_url` must be
the public HTTPS address the channel can reach. Their tests run against fixtures made from the
channels' documented samples with test keys (`crates/plugins/<name>/fixtures`); no fixture
holds a real merchant key.

### WeChat Pay

`builtin:wechat-pay`: WeChat Pay API v3 (微信支付 APIv3), as a directly connected merchant
(直连商户).

| Client | Method | |
| --- | --- | --- |
| Computer browser | `native` (QR code) | Scanned with WeChat. Needs `appid`. |
| Phone browser | `h5` (redirect), or `native` | H5 with `h5 = true`, for merchants that have H5 payments; otherwise the QR code. |
| Mini program | `jsapi` (`wx.requestPayment`) | Needs `mini_program_appid`, and the payer's openid, which the mini program's session has. |
| WeChat's browser | none | JSAPI there needs a 公众号's openid, which accounts do not have: the page says to open it in the phone's browser. |

```toml
[payments.wechat-pay]
plugin = "builtin:wechat-pay"
currencies = ["CNY"]
http_hosts = ["api.mch.weixin.qq.com"]
[payments.wechat-pay.settings]
mchid = "1900000000"
serial_no = "5157F09EFDC096DE15EBE81A47057A7232F1B8E1"
appid = "wx0000000000000000"
mini_program_appid = "wx1111111111111111"
platform_key_id = "PUB_KEY_ID_0000000000000000000000000000"
[payments.wechat-pay.keys]
merchant = "keys/wechatpay/apiclient_key.pem"
platform = "keys/wechatpay/pub_key.pem"
api_v3 = "keys/wechatpay/api_v3.key"
```

| Setting | |
| --- | --- |
| `mchid` | The merchant number (商户号). |
| `serial_no` | The serial number of the merchant's API certificate (商户 API 证书序列号), in hex. |
| `appid` | The AppID that Native and H5 payments are made for: a 公众号, 网站应用 or app bound to the merchant. Without it, browsers get no WeChat Pay method. |
| `mini_program_appid` | The mini program's AppID (`[wechat] appid`), bound to the merchant. Without it, the mini program gets no method. |
| `platform_key_id` | The ID of WeChat Pay's public key (`PUB_KEY_ID_...`, 微信支付公钥模式). Leave it out for merchants that verify with platform certificates (平台证书模式): the plugin then fetches them from `/v3/certificates`, checks their signature, and keeps them for 12 hours in its store. |
| `h5` | `true` when the merchant has H5 payments (H5 支付): phones' browsers get WeChat's page instead of the QR code. |

| Key | |
| --- | --- |
| `merchant` | The merchant's API private key (`apiclient_key.pem`), which signs requests. |
| `platform` | WeChat Pay's public key (`pub_key.pem`), with `platform_key_id`. |
| `api_v3` | The APIv3 key (APIv3 密钥): a file of its 32 characters. It decrypts notifications and platform certificates. |

The notification's signature, its time (within 5 minutes of the server's) and its merchant are
checked before its resource is decrypted; the plugin answers `204` to what it took and `4xx`
with `{"code":"FAIL"}` to what it did not, so WeChat Pay sends it again. Refunds go to
`/v3/refund/domestic/refunds` with the engine's refund number as `out_refund_no`; their
results come back in notifications too.

### Alipay

`builtin:alipay`: Alipay's open platform (支付宝开放平台), with RSA2 keys.

| Client | Method | |
| --- | --- | --- |
| Computer browser | `page` (redirect) | 电脑网站支付, `alipay.trade.page.pay`. |
| Phone browser | `wap` (redirect) | 手机网站支付, `alipay.trade.wap.pay`. |
| WeChat's browser, mini program | none | Alipay does not open there. |

```toml
[payments.alipay]
plugin = "builtin:alipay"
currencies = ["CNY"]
http_hosts = ["openapi.alipay.com"]
[payments.alipay.settings]
app_id = "2021000000000000"
[payments.alipay.keys]
app = "keys/alipay/app_private_key.pem"
alipay = "keys/alipay/alipay_public_key.pem"
```

| Setting | |
| --- | --- |
| `app_id` | The application's APPID. |
| `app_cert_sn`, `alipay_root_cert_sn` | Certificate mode (公钥证书模式) only: the SN of the application's public-key certificate (`appCertPublicKey_<APPID>.crt`) and of Alipay's root certificate (`alipayRootCert.crt`). Alipay's server SDKs compute both (the MD5 of a certificate's issuer and serial number; for the root, of each of its RSA certificates, joined with `_`); they change only when the certificates are renewed. |
| `gateway` | Alipay's gateway, `https://openapi.alipay.com/gateway.do` by default. For the sandbox, `https://openapi-sandbox.dl.alipaydev.com/gateway.do`, with its host in `http_hosts`. |

| Key | |
| --- | --- |
| `app` | The application's private key (应用私钥), PKCS#8 or PKCS#1 PEM. Alipay's tool writes it as bare Base64: wrap it in `-----BEGIN PRIVATE KEY-----` lines. |
| `alipay` | Alipay's public key (支付宝公钥) as PEM in public-key mode; Alipay's public-key certificate (`alipayCertPublicKey_RSA2.crt`) in certificate mode. |

The buyer pays on Alipay's page and comes back to the order's page, which asks Alipay where the
order stands; Alipay's notification (`trade_status` `TRADE_SUCCESS` or `TRADE_FINISHED`) does
the same. The plugin answers `success` to what verifies and `fail` to what does not. Refunds
use `alipay.trade.refund` with the engine's refund number as `out_request_no`, and are
confirmed in the answer.

## Writing a plugin in Rust

Plugins are built for the target `wasm32-wasip2`, which produces components directly:

```sh
rustup target add wasm32-wasip2
cargo new --lib my-channel
```

`Cargo.toml`:

```toml
[package]
name = "my-channel"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
# The tag of the server release the plugin is for; `features`: "payment" or "product".
gono-plugin-sdk = { git = "https://github.com/gonolab/gono.cloud", tag = "server-vX.Y.Z", features = ["payment"] }
serde_json = "1"

[profile.release]
opt-level = "s"
lto = true
strip = true
```

`src/lib.rs`, a channel whose notifications are JSON signed with HMAC-SHA256:

```rust
use gono_plugin_sdk::crypto::{self, Secret};
use gono_plugin_sdk::encoding::base64_decode;
use gono_plugin_sdk::payment::{
    Action, Channel, Error, Method, MethodKind, NotificationRequest, Notified, Order, Payer,
    RefundRequest, Report, ReportKind, header, json_answer, notified,
};
use gono_plugin_sdk::types::Client;
use serde_json::json;

struct MyChannel;

impl Channel for MyChannel {
    fn methods(client: Client, _language: String) -> Vec<Method> {
        match client {
            Client::Browser => vec![Method {
                id: "qr".into(),
                kind: MethodKind::Qr,
                label: "Scan to pay".into(),
            }],
            _ => Vec::new(),
        }
    }

    fn create(order: Order, _method: String, _return_url: String, _payer: Payer) -> Result<Action, Error> {
        // Call the channel's API with gono_plugin_sdk::http::send(...) and return its answer.
        Ok(Action::Qr(format!("https://pay.example.com/{}", order.number)))
    }

    fn notification(request: NotificationRequest) -> Notified {
        let signature = header(&request, "x-signature").and_then(base64_decode);
        let expected = crypto::hmac_sha256(&Secret::Named("notify".into()), &request.body);
        if signature.is_none() || expected.ok() != signature {
            return notified(json_answer(401, &json!({"code": "SIGN_ERROR"})));
        }
        // Read the body into reports: the engine checks each against its order.
        let mut answer = notified(json_answer(200, &json!({"code": "SUCCESS"})));
        answer.reports.push(Report {
            order: "...".into(),
            kind: ReportKind::Paid,
            channel_ref: Some("...".into()),
            amount: None,
            at: None,
            refund: None,
        });
        answer
    }

    fn query(_order: Order) -> Result<Report, Error> {
        Err(Error::Unsupported)
    }

    fn close(_order: Order) -> Result<(), Error> {
        Ok(())
    }

    fn refund(_order: Order, _refund: RefundRequest) -> Result<Report, Error> {
        Err(Error::Unsupported)
    }
}

gono_plugin_sdk::export_payment!(MyChannel);
```

A product plugin implements `gono_plugin_sdk::product::Product`, whose functions all have
defaults, and exports it with `export_product!`. `crates/plugins/example-product` uses every
hook: a lifetime plan bought once, a note on grants, licence fields by tier, codes that double
the months, partner codes it verifies itself, events counted once, and a page with a form.

Build, then check what came out:

```sh
cargo build --release --target wasm32-wasip2
gono-cloud plugin check target/wasm32-wasip2/release/my_channel.wasm
```

`plugin check` prints the world, the WIT version, the SHA-256 to put in `plugin_sha256`, the
size, the exports and the imports, and whether the component loads. Components in other
languages work the same way, as long as their toolchain targets the component model and WASI
0.2 (`wit-bindgen` for C, `componentize-py`, `jco`, TinyGo): they import only the interfaces
below and export one of the worlds.

## The WIT

`wit/types.wit` holds the shared types, `wit/imports.wit` the imports, and `wit/payment.wit`
and `wit/product.wit` the worlds with the types of their exports. The comments in those files
are the reference; this section is the map.

### Imports

| Interface | Worlds | |
| --- | --- | --- |
| `context` | both | The plugin's id, the server's base URL, its settings as JSON. |
| `log` | both | A line in the server log at a level, tagged with the plugin. |
| `clock` | both | The current time. |
| `random` | both | Secure random bytes. |
| `http` | both | HTTPS requests to `http_hosts`. |
| `crypto` | both | SHA-256, HMAC-SHA256, signatures, AES-256-GCM and certificate chains, with keys of the configuration by name. |
| `store` | both | A key-value store of the plugin's own, in the server's database. |
| `accounts` | product | An account's name, language, age and whether it has an email address. |
| `commerce` | product | The product's own entitlements and orders; `grant`, `set-seats` and `revoke` with `allow_grant`. |
| `wechat` | payment | The mini program's access token and HMAC with a user's session key, with `wechat = true`. |

The server also gives the WASI 0.2 interfaces a Rust standard library needs (`wasi:io`,
`wasi:clocks`, `wasi:random`, `wasi:cli` without environment variables or arguments). A
component that imports other WASI interfaces (`wasi:filesystem`, `wasi:sockets`) loads, but
calling them traps; `plugin check` lists them as trapping. Any other import refuses the
component.

### The payment world

| Export | | Without it |
| --- | --- | --- |
| `channel` | `supports`, `methods`, `create`, `notification`, `query`, `close`, `refund` | Required. |
| `receipts` | `receipt`: store receipts a device or the mini program sends | `supports().receipts` must be false. |
| `mandates` | `mandate-create`, `mandate-charge`, `mandate-cancel`: auto-renewal | `supports().mandates` must be false. |

The plugin verifies what the channel sends and says what it means (`report`, `store-purchase`,
`mandate-report`); the engine checks each against its own records (amount, currency, a
transaction not seen before) and acts once. A notification that does not verify yields no
reports and the answer the channel expects for a failure. `Error::Failed` is for the channel
failing, `Error::Refused` for a refusal the buyer reads, and `Error::Unsupported` for what the
channel cannot do.

What the engine expects of a channel:

- `create` charges `order.price` (the order's amount after coupons and credit), names the
  order by `order.number` at the channel, and lets the payment expire at `order.expires`. A
  `qr` action is the QR code's text (the server draws it), a `redirect` an HTTPS URL, a
  `client-call` the JSON the client passes on (the mini program's `wx.requestPayment`).
  Methods of kind `client-call` are offered in the mini program only, the others on the web
  only.
- `query` answers `pending` for an order the channel does not know yet, and a `paid` report
  with the channel's transaction id and the amount; `close` succeeds for an order the channel
  does not know, and is refused for one it has the money of.
- `refund` is idempotent on `refund.number`: the watcher asks again with the same number until
  the channel says `refunded` (with the channel's id of the refund) or refuses. A refund that
  takes time answers `refund-pending`.
- A report of a refund carries `refund`, the number the engine asked with, when there is one;
  a refund made in the channel's own console comes without it and is recorded as reported.

### The product world

Every export is optional; the server uses the default of each one a component leaves out.

| Export | Called | Default |
| --- | --- | --- |
| `may-buy` | before an order is placed | allowed |
| `adjust-grant` | before any grant (admin, code, order, store, trial) | unchanged |
| `licence-claims` | when a licence token is signed | no extra fields |
| `redeem` | when an account redeems a valid code of the engine | the code's grant |
| `redeem-foreign` | for text that is no code of the engine | not accepted |
| `on-event` | for each event of the product, at least once, in order per account | nothing |
| `handle` | `/products/<slug>/x/<path>` and `/gono/v1/products/<slug>/x/<path>` | `404` |

Pages are blocks the server renders in the site's layout and style (Markdown, buttons, forms,
QR codes, notices, tables, prices, polling), so a plugin never writes HTML and never sees
cookies or tokens: `principal` says who is asking, as the server authenticated them. Events
have stable ids; a plugin that must act once per event marks it with `store.add`.

### Versions

The package's version is the contract. A server serves components built for `1.0` up to its
own minor version: minor versions only add (new interfaces, new functions, new events behind a
new export), and a component built for a newer minor version than the server's is refused with
the versions in the message. A major version would be a new package version that the server
serves alongside the old one for a while.

## Imports and limits

| Limit | |
| --- | --- |
| Time | 5 seconds a call; a call's first `http.send` lengthens it to 30 seconds. A call over its time traps. |
| Memory | 64 MiB per instance; growing past it traps. |
| Calls at once | 32 across all plugins; a call waits up to 5 seconds for a slot, then fails as busy. |
| Output | Standard output and error are kept up to 16 KiB per call; the last 1 KiB goes into the log when a call traps. |
| `log` | 4 KiB a message. |
| `random` | 65 536 bytes a call. |
| `http` | HTTPS only, to `http_hosts`; 10 seconds; bodies up to 1 MiB both ways. |
| `store` | Keys 1 to 255 bytes, values up to 64 KiB, 10 000 keys per plugin, `list-keys` up to 1000. |

A trap (a panic, a timeout, memory, a host error) fails that one call; the plugin's next call
runs in a fresh instance, and the server and other plugins carry on. Every call starts from a
fresh instance, so a plugin keeps nothing in memory between calls: what it must remember goes
into `store`.

**`http`.** The URL must be `https://` without user name or password, and its host (with the
port, unless it is 443) one of `http_hosts`. The plugin may not set `host`, `content-length`,
`transfer-encoding`, `connection` or `upgrade`. Redirects are followed to the same host and
scheme, at most five; a redirect elsewhere comes back as the answer. TLS trusts the Mozilla
roots (`webpki-roots`), not the system's; no proxy is used. Requests carry
`user-agent: gono-cloud/<version>` unless the plugin sets its own.

**`crypto`.** Private keys are PEM: PKCS#8 (RSA, P-256, Ed25519) or PKCS#1 (RSA). Convert a
SEC1 EC key (`BEGIN EC PRIVATE KEY`) with `openssl pkcs8 -topk8 -nocrypt -in key.pem -out
key.pk8.pem`. Public keys are SPKI or PKCS#1 PEM, or a certificate. Signatures: RSA PKCS#1 v1.5
and PSS with SHA-256, ECDSA P-256 with SHA-256 (DER or fixed `r || s`), Ed25519. `verify-chain`
checks a chain against roots of the configuration or the plugin's own, at a given time, and
returns the leaf's subject, issuer, serial, validity and public key.

**`store`.** Each plugin has its own keys (`payment:<id>` and `product:<slug>` never meet).
Expired keys read as missing and the janitor deletes them. `add` sets a key only if it is
missing, for work done once.

## The SDK

`gono-plugin-sdk` (`crates/plugin-sdk`) generates the bindings with `wit-bindgen` and adds:

- the imports as modules: `context`, `log`, `clock`, `random`, `http`, `crypto`, `store`,
  `types`; `product::{accounts, commerce}` and `payment::wechat`;
- `payment::Channel` and `export_payment!`, with defaults for `supports`, receipts and
  mandates;
- `product::Product` and `export_product!`, with the defaults of the table above, and helpers
  for answers: `page`, `json`, `markdown`, `notice`;
- `payment::{json_answer, notified, header}` for notifications;
- `settings::<T>()` (the settings into a `serde` type), `now()`, and the log macros `debug!`,
  `info!`, `warn!`, `error!`;
- `encoding` (Base64, Base64url, hex), `form` (URL-encoded forms) and `money` (`28.80` to and
  from minor units).

The imports exist only inside the server: in a native build (`cargo test`) calling one panics.
Test pure helpers natively and the plugin with `plugin test`.

## Testing

`gono-cloud plugin test <plugin> <fixture.json>` loads a plugin (a file or `builtin:<name>`,
no pin needed) and makes the calls of a fixture against it, with the fixture's configuration
and time, and HTTP answered from recordings. Nothing reaches the network or a database: the
store is in memory, and `accounts`, `commerce` and `wechat` are unavailable.

```json
{
  "world": "payment",
  "id": "test-pay",
  "now": 1800000000,
  "settings": {"api": "https://api.example.com"},
  "keys": {"notify": "notify.key"},
  "http-hosts": ["api.example.com"],
  "http": [
    {"request": {"method": "get", "url": "https://api.example.com/orders/A1"},
     "response": {"status": 200, "body": "{\"state\":\"paid\",\"transaction\":\"T9\"}"}}
  ],
  "calls": [
    {"call": "supports", "expect": {"receipts": true}},
    {"call": "methods", "client": "browser", "language": "en"},
    {"call": "notification",
     "request": {"headers": [["x-signature", "..."]], "body": "{\"order\":\"A1\"}"},
     "expect": {"answer": {"status": 200}}},
    {"call": "query", "order": {"id": 1, "number": "A1", "...": "..."},
     "expect": {"ok": {"kind": "paid", "channel-ref": "T9"}}}
  ]
}
```

- `world` (optional) is the world the plugin must have; `id`, `base-url`, `now`, `settings`,
  `keys`, `http-hosts`, `allow-grant` and `wechat` are its configuration. Paths of keys are
  relative to the fixture.
- `http` lists the exchanges the plugin is expected to make. Each request gets the first
  unused exchange with its method, its URL and, when the exchange gives one, its body; an
  exchange gives a `response` (`status`, `headers`, `body`) or an `error` (as the `http`
  import's). A request with no such exchange gets `failed`. The host's own checks
  (`http-hosts`, HTTPS, headers, sizes) apply as in the server.
- `calls` are made in order. `call` is an export's function in WIT spelling (`notification`,
  `mandate-charge`, `redeem-foreign`, `handle`, ...), and its arguments are fields of the same
  names as the WIT's parameters, in kebab-case. Bodies are text, or `{"base64": "..."}` for
  bytes.
- Outputs are JSON: a `result` as `{"ok": ...}` or `{"err": ...}`, a failed call (a trap, a
  timeout) as `{"call-error": "..."}`. `expect` matches when every field it names matches,
  arrays element by element, so it names only what the test is about.

The command prints each call's output and whether it matched, and exits with status 1 if any
did not. `crates/plugins/test-plugin/fixtures/notify.json` is a complete fixture.

## Operating

- `gono-cloud plugin check <file|builtin:name>`: what a component is and whether it loads.
- `gono-cloud config check` loads every `[payments.<id>]` plugin as `serve` would and lists
  each with its version and hash.
- `serve` loads them at start and refuses to start if one fails (a wrong hash, a wrong world,
  a missing key file).
- `gono-cloud plugin reload` checks the plugins of the configuration file and asks the running
  server to load them again (through the database, within 5 seconds); `kill -HUP` does the
  same. The server re-reads `[payments]` only, and replaces the plugins all at once: if one
  fails to load, the running ones stay and the log says why.
- The log tags each plugin's lines with `plugin=<id>` under the target `gono::plugin`, and
  records every call that traps, times out or is refused.

The server's Cargo feature `plugins` (on by default) carries the WebAssembly runtime. Built
without it (`--no-default-features`), the binary is smaller and builds faster; `plugin check`
and `plugin test` say plugins are not supported, and a configuration with `[payments.<id>]`
does not start.
