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

> **Status.** Product plugins are complete: the engine calls their hooks, serves their pages
> and endpoints and delivers their events. The commerce engine pays orders through the payment
> plugins of `[payments.<id>]`: the purchase pages and the mini program start payments, the
> notify route and the watcher take their reports, and refunds go through them
> ([deployment.md, Payments](deployment.md#payments)). Store receipts and auto-renewal (the
> `receipts` and `mandates` exports) are wired too: devices and the mini program send
> receipts to the server, and the renewal job notices, charges and cancels mandates
> ([Auto-renewal](deployment.md#auto-renewal), [Store channels](#store-channels)).

## Contents

- [Configuration](#configuration)
- [Official channels](#official-channels)
- [Writing a plugin in Rust](#writing-a-plugin-in-rust)
- [The WIT](#the-wit)
- [Product plugins in the engine](#product-plugins-in-the-engine)
- [Imports and limits](#imports-and-limits)
- [The SDK](#the-sdk)
- [Testing](#testing)
- [Store channels](#store-channels)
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
api-v3 = "keys/wechatpay/api-v3.key"

[payments.huawei-iap]                   # a store channel, from a file
plugin = "plugins/huawei-iap.wasm"
plugin_sha256 = "9f2c..."               # gono-cloud plugin check prints it
http_hosts = ["orders-drcn.iap.cloud.huawei.com.cn"]
[payments.huawei-iap.skus]              # store product id -> product and plan
"example.pro.year" = { product = "example-app", plan = "pro-year" }

[products.example-app]                  # the product's other fields: docs/deployment.md
name = "Example App"
class = "licence-only"
plugin = "plugins/example-app.wasm"     # a product plugin
plugin_sha256 = "3b0c..."
allow_grant = true                      # commerce.grant, set-seats and revoke
http_hosts = ["hooks.example.com"]
[products.example-app.settings]
webhook_url = "https://hooks.example.com/gono"
[products.example-app.keys]
webhook = "keys/example-app/webhook.key"
```

| Field | |
| --- | --- |
| `plugin` | `builtin:<name>`, or the path of a `.wasm` file (relative to the configuration file). |
| `plugin_sha256` | Required for a file, refused for a builtin: the file's SHA-256 in hex. A file whose hash differs is not loaded, so replacing it takes a change of the configuration too. A built-in plugin is not pinned: it is part of the binary, so checking the binary's release checks it, and upgrading the server upgrades it. |
| `currencies` | The ISO 4217 codes the channel charges. |
| `http_hosts` | The only hosts the plugin may send requests to: `host`, or `host:port` for a port other than 443. Empty: no requests. |
| `settings` | A table handed to the plugin as JSON (`context.settings`). No secrets: anyone who can read the log of `config check` sees them. |
| `keys` | Key files by name, relative to the configuration file. The server reads them; the plugin passes the name to `crypto` and never sees the bytes. Keep them `0600` or `0640`: the server warns about files every user can read, and not about files its group may read, since `0640` owned by root with the service's group is the documented setup. |
| `skus` | Store channels: each store product id and the product and plan it buys. |
| `sandbox` | Store channels: `true` takes purchases of the store's test environment (`store-purchase` `environment` `sandbox`) like real ones, for a test server. Default `false`: they are not taken (`unsupported`, logged). |
| `wechat` | `true` lets the plugin use the `wechat` import (the mini program's virtual payment); needs `[wechat]`. |
| `allow_grant` | Products: `true` lets the plugin grant, set seats and revoke through `commerce`. Default `false`. A `redeem-foreign` answer grants without it ([Product plugins in the engine](#product-plugins-in-the-engine)). |

A product's `plugin`, `plugin_sha256`, `allow_grant`, `http_hosts`, `keys` and `settings` are
the same fields in `[products.<slug>]`; `allow_grant`, `http_hosts`, `keys` and `settings`
need a `plugin`. Product plugins are files: no product plugin is built in.

The id (`wechat-pay`) names the channel in URLs and orders: 1 to 32 lower-case letters, digits
and `-`, not starting with `-`. It also keeps the plugin's store apart from every other
plugin's; a product plugin's id is its product's slug.

Key files are PEM (private keys, public keys, certificates) or raw bytes (symmetric keys such
as HMAC or AES keys). A symmetric key file that is UTF-8 text loses one trailing line break, so
`echo secret > notify.key` gives the key `secret`.

## Official channels

Two channels are built in. Both take one-time payments in CNY; WeChat Pay also renews
automatically ([委托代扣](#auto-renewal-委托代扣)) when configured for it. Their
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
| Mini program | `jsapi` (`wx.requestPayment`) | Needs `mini_program_appid`, and the payer's openid (`payer.platform-id`), which the mini program's session has. |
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
api-v3 = "keys/wechatpay/api-v3.key"
```

| Setting | |
| --- | --- |
| `mchid` | The merchant number (商户号). |
| `serial_no` | The serial number of the merchant's API certificate (商户 API 证书序列号), in hex. |
| `appid` | The AppID that Native and H5 payments are made for: a 公众号, 网站应用 or app bound to the merchant. Without it, browsers get no WeChat Pay method. |
| `mini_program_appid` | The mini program's AppID (`[wechat] app_id`), bound to the merchant. Without it, the mini program gets no method. |
| `platform_key_id` | The ID of WeChat Pay's public key (`PUB_KEY_ID_...`, 微信支付公钥模式). Leave it out for merchants that verify with platform certificates (平台证书模式): the plugin then fetches them from `/v3/certificates`, checks their signature, and keeps them for 12 hours in its store. |
| `h5` | `true` when the merchant has H5 payments (H5 支付): phones' browsers get WeChat's page instead of the QR code. |

| Key | |
| --- | --- |
| `merchant` | The merchant's API private key (`apiclient_key.pem`), which signs requests. |
| `platform` | WeChat Pay's public key (`pub_key.pem`), with `platform_key_id`. |
| `api-v3` | The APIv3 key (APIv3 密钥): a file of its 32 characters. It decrypts notifications and platform certificates. |

The notification's signature, its time (within 5 minutes of the server's) and its merchant are
checked before its resource is decrypted; the plugin answers `204` to what it took and `4xx`
with `{"code":"FAIL"}` to what it did not, so WeChat Pay sends it again. Refunds go to
`/v3/refund/domestic/refunds` with the engine's refund number as `out_refund_no`; their
results come back in notifications too.

#### Auto-renewal (委托代扣)

With `papay` in its settings, WeChat Pay signs mandates (委托代扣, periodic deductions of
directly connected merchants) for auto-renewal ([deployment.md](deployment.md#auto-renewal)).
The merchant needs 委托代扣 enabled on the merchant platform, an auto-renewal template (模板)
and its API v2 key, which these calls still sign with. With `bills_plan_id`, a second template
whose deductions vary (非固定金额), it also signs mandates of postpaid bills
([deployment.md](deployment.md#automatic-payment-of-bills)): `supports().bills` is true, and
those mandates are signed with that template, each charge a bill's amount up to the cap:

```toml
[payments.wechat-pay.settings.papay]
plan_id = "12535"                       # the template's ID (模板ID)
bills_plan_id = "12536"                 # optional: a template of non-fixed amounts, for bills
sign_type = "HMAC-SHA256"               # or "MD5"; how API v2 requests are signed
[payments.wechat-pay.keys]
api-v2 = "keys/wechatpay/api-v2.key"    # the API v2 key (API 密钥): a file of its 32 characters
```

| Client | Signing with the first payment | Signing alone (a trial, bills) |
| --- | --- | --- |
| Computer browser | QR code (`/pay/contractorder`, `NATIVE`) | not offered |
| Phone browser | WeChat's page with `h5 = true` (`MWEB`), otherwise not offered | `/papay/h5entrustweb` with `h5 = true` |
| WeChat's browser | none (as for one-time payments) | `/papay/entrustweb` |
| Mini program | `wx.requestPayment` (`JSAPI`) | `wx.navigateToMiniProgram` to WeChat's signing mini program |

- The contract code (`contract_code`) and the account WeChat shows are the mandate's number
  (`M…`), the request serial its ID. Signing and cancelling are reported by notification
  (`change_type` `ADD` or `DELETE`) and by `/papay/querycontract`.
- Before each charge the plugin sends the pre-debit notice (预扣费通知,
  `/v3/papay/contracts/{contract_id}/notify`, APIv3), which WeChat takes between 07:00 and
  22:00 China time; outside those hours the engine asks again later. The charge
  (`/pay/pappayapply`, trade type `PAP`) is made from the start of the second day after the
  notice. WeChat answers it later: by notification or `/pay/orderquery`.
- Cancelling uses `/papay/deletecontract`. A mandate's orders are queried with
  `/pay/orderquery` and closed here only when WeChat reports them neither paid nor being paid.
- Notifications of 委托代扣 are XML signed with the API v2 key; the plugin checks the signature
  (`MD5` or `HMAC-SHA256`, as `sign_type` says) and the merchant, refuses documents with a
  `DOCTYPE`, and answers `<return_code>SUCCESS</return_code>` or `FAIL`.

The fixtures `wechat-pay-papay.json` are made from the documented samples with test keys
(`fixtures/keys`, including `api-v2.key`), like the others.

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
defaults, and exports it with `export_product!`, listing the hooks it overrides:

```rust
gono_plugin_sdk::export_product!(MyProduct, hooks: [may_buy, on_event, handle]);
```

The server then calls those only, and queues the product's events only for a plugin that lists
`on_event`. Without the list (`export_product!(MyProduct)`) it calls every hook, and the
defaults answer where the plugin keeps them. A name that is no hook does not compile; a hook
left out of the list is never called, even if the plugin overrides it.
`crates/plugins/example-product` uses every hook: a lifetime plan bought once, a note on
grants, licence fields by tier, codes that double the months, partner codes it verifies itself,
events counted once, and a page with a form.

Build, then check what came out:

```sh
cargo build --release --target wasm32-wasip2
gono-cloud plugin check target/wasm32-wasip2/release/my_channel.wasm
```

`plugin check` prints the world, the WIT version, the SHA-256 to put in `plugin_sha256`, the
size, the exports and the imports, a product plugin's hooks (those the server calls), and
whether the component loads. Components in other languages work the same way, as long as their
toolchain targets the component model and WASI 0.2 (`wit-bindgen` for C, `componentize-py`,
`jco`, TinyGo): they import only the interfaces below and export one of the worlds.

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
| `http` | both | HTTPS requests to `http_hosts`; `send-with-secrets` adds headers whose values are secrets of the configuration's `keys`, which the plugin names and never reads. |
| `crypto` | both | SHA-256, HMAC-SHA256, keyed digests, signatures, AES-256-GCM and certificate chains, with keys of the configuration by name. |
| `store` | both | A key-value store of the plugin's own, in the server's database. |
| `accounts` | product | An account's name, language, age, whether it has an email address and the organization it holds; what it stores, its quota and grace period (`get-storage`). |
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
| `mandates` | `mandate-create`, `mandate-notice`, `mandate-charge`, `mandate-query`, `mandate-cancel`: auto-renewal, and automatic payment of bills with `supports().bills` | `supports().mandates` must be false. |

The plugin verifies what the channel sends and says what it means (`report`, `store-purchase`,
`mandate-report`); the engine checks each against its own records (amount, currency, a
transaction not seen before) and acts once. A notification that does not verify yields no
reports and the answer the channel expects for a failure. `Error::Failed` is for the channel
failing, with a `failure`: the `message` for the log, whether trying again may succeed
(`transient`; false when the same request fails again until somebody changes something) and
when the channel says to (`retry-after`, seconds). `Error::Refused` is for a refusal the buyer
reads, and `Error::Unsupported` for what the channel cannot do. An `other` error, of a later
server, counts as a transient `failed`.

What the engine expects of a channel:

- `methods` gets a `method-request`: the client, the page's language, the currency (empty
  when the server only names the channel, as in "paid with ..."), the `amount` when one
  amount is known (the checkout page of one plan, a bill; none on a page of several plans and
  when the engine checks that the chosen method is still offered), and the `purpose`, which
  this server sends as `purchase` only (an auto-renewal signed without an order names its
  channel, not a method). Methods of kind `client-call` are offered in the mini
  program only; `qr`, `redirect` and `instructions` on the web only; an `other` kind nowhere.
- `create` charges `order.price` (the order's amount after coupons and credit), names the
  order by `order.number` at the channel, and lets the payment expire at `order.expires`. The
  order says what it buys (`kind`, `quantity`) and, for an organization's holder, the
  `organization`. A `qr` action is the QR code's text, 1 to 1024 bytes (the server draws it);
  a `redirect` an HTTPS URL; a `post-form` an HTTPS URL and fields (at most 64, 16 KiB in all,
  each named), which the server's page posts at once (its `form-action` lets that URL's origin
  through); a `client-call` the JSON the client passes on (the mini program's
  `wx.requestPayment`); `instructions` plain text of at most 4 KiB in the page's language
  (where to transfer how much with which reference), which the server shows on a page after
  checkout and again when the buyer opens the order to pay it, while the order waits for the
  channel's report as for any method. An action the server cannot use (one beyond these
  limits, or an `other` action of a later server) closes the order, and the buyer is told the
  method is not available.
- `query` answers `pending` for an order the channel does not know yet, and a `paid` report
  with the channel's transaction id and the amount; `close` succeeds for an order the channel
  does not know, and is refused for one it has the money of. `action-needed` is `pending` while
  the buyer must confirm the payment with their bank first (3-D Secure, SCA): the server logs
  it, and the channel asks the buyer and reports the result. A `paid` report may carry the
  channel's `fee` and the `tax` it collected; the server notes them in the account's audit log
  (`payment.fees`).
- Disputes (chargebacks) come as reports too, with the channel's id of the dispute as
  `channel-ref`. `dispute-opened` and `dispute-won` change nothing but are noted in the
  account's audit log (`payment.dispute`, `payment.dispute_won`) and the server's log for the
  admin to answer at the channel. `dispute-lost` is recorded once per dispute as a refund of
  `amount` (all the payment has left without one) that takes back everything the order gave
  (`payment.dispute_lost`; `order-refunded` tells it with the origin `dispute`); a dispute
  won after it was reported lost stays a refund, and the admin grants again by hand. A report
  of an `other` kind is ignored and logged.
- `refund` is idempotent on `refund.number`: the watcher asks again with the same number until
  the channel says `refunded` (with the channel's id of the refund) or refuses. A refund that
  takes time answers `refund-pending`.
- A report of a refund carries `refund`, the number the engine asked with, when there is one;
  a refund made in the channel's own console comes without it and is recorded as reported.
- `receipt` verifies a store's receipt for the account that sent it and returns every
  purchase it proves ([Store channels](#store-channels) says what a `store-purchase` holds);
  the engine takes each once. A receipt the store refuses is a `refusal` the device or mini
  program reads (`422`, its code as `reason`). A notification's purchases come in
  `notified.purchases`. `receipt-request.language` is the language of the device's or mini
  program's request.
- `mandate-create` starts signing `mandate` (`mandate.number`, unique, is the channel's
  contract code); with `first`, the first period is paid in the same step, as `create` would,
  with `method`, the buyer's chosen method of the channel (none for bills). A channel that
  signs with some of its methods only answers `unsupported` for another. `mandate.period` is
  the plan's length (`months(n)` or `days(n)`; a month for bills), and `mandate.anchor` where
  the periods it pays start: the end of the time paid (with `first`, the end of the period
  that payment pays); of bills, the start of the next month in the sale's `utc_offset`. Both
  are for a channel that signs a schedule; the engine still asks for each charge itself.
  The channel reports the signature (`mandate-report` `signed`, with its own id of the
  contract) in a notification (`notified.mandates`) or `mandate-query`, and a cancellation at
  the channel (`cancelled`) the same way. `suspended` (the channel paused the mandate) is
  logged and changes nothing: its charges fail until the channel reports it `signed` again or
  `cancelled`. A report of an `other` kind is ignored and logged.
- A mandate of `kind` `bills` pays an account's postpaid bills: it is signed alone (no
  `first`), its `plan` is `bills`, its `price` the most one charge may be, and each charge is
  one bill's amount, which varies. Only a channel whose `supports().bills` is true is offered
  for it; refuse (`unsupported`) a kind the channel cannot sign. Its notice and charge come
  as soon as a bill is issued.
- Before each period, the engine calls `mandate-notice` (a few days before the time paid
  ends; none, the SDK's default, or `unsupported` when the channel needs no notice), then
  `mandate-charge` with an order whose `mandate` is the contract's id, not before the time the
  notice returned. A charge the channel accepts and decides later answers `pending`; its result
  comes like any payment's. `refused`, and a `failed` that is not `transient`, fail the charge
  (tried again with backoff); a transient `failed` asks again with the same order, which the
  channel charges once, after its `retry-after` (at least 30 minutes, at most a day). A notice
  that fails is handled the same way. `mandate-cancel` succeeds for a contract the channel no
  longer has.

### The product world

Every export is optional; the server uses the default of each one a component leaves out.

A component may also export `hooks`, whose `implemented` returns the names of the hooks it
implements (`may-buy`, `on-event`, ...: the names of the exports below). The server calls it
once when it loads the plugin, and then treats each hook left out as not exported: it never
calls it, answers its default, and without `on-event` queues no events for the product. A hook
listed must be exported, a name that is no hook of the server refuses the plugin (it was built
for a later server), and a trap of `implemented` fails the load. This is for components that
export more hooks than they implement, as those built with the SDK do; a component without
`hooks` implements the hooks it exports. Elsewhere in this guide, a plugin that "exports" a
hook has it in this sense.

| Export | Called | Default |
| --- | --- | --- |
| `may-buy` | before an order is placed | allowed |
| `adjust-grant` | before any grant (admin, code, order, trial) | unchanged |
| `licence-claims` | when a licence token is signed | no extra fields |
| `redeem` | when an account redeems a valid code of the engine | the code's grant |
| `redeem-foreign` | for text that is no code of the engine | not accepted |
| `on-event` | for each event of the product, at least once, in order per account | nothing |
| `handle` | `/products/<slug>/x/<path>` and `/gono/v1/products/<slug>/x/<path>` | `404` |
| `top-up-bonus` | before a paid order of a credits plan adds its credits | no bonus |

Pages are blocks the server renders in the site's layout and style (Markdown, buttons, forms,
QR codes, notices, tables, prices, polling), so a plugin never writes HTML and never sees
cookies or tokens: `principal` says who is asking, as the server authenticated them. Events
have stable ids; a plugin that must act once per event marks it with `store.add`.
[Product plugins in the engine](#product-plugins-in-the-engine) says what the engine does with
each answer.

### Versions

The package's version is the contract, and `1.0.0` is frozen with server 4.0.0. The component
model matches records, variants and enums exactly, so none of them changes once released: a
record that gained a field or a variant that gained a case would break every plugin built
before. Later servers grow the package in three ways that change no type (`wit/types.wit` says
it in full):

- **Interfaces and functions.** A new hook is a new export, which `implemented` names; a new
  service is a new import or a new function of one.
- **`other` cases.** Every variant a later server may grow ends in `other(extension)`, where
  `extension` is the case's `name` and its facts as a JSON object in text (`data`). Each type
  says what the receiving side does with an `other` it does not know: a plugin treats it as the
  nearest case or ignores it, and the server refuses it clearly or ignores and logs it (an
  action of `create` closes the order, a page's block is left out, a report is ignored, an
  algorithm of `crypto` or a method of `http` is answered `unsupported` or `forbidden`). A
  plugin sends `other` only for a case a server's documentation names. A plugin that matches
  these variants needs an arm for `other`, which Rust's exhaustive matches ask for.
- **`extra` fields.** Records likely to grow end in `extra: string`: a JSON object as text
  (empty means `{}`) under keys in lower case with `-`. Both sides read the keys they know and
  ignore the others, and whoever has nothing to add sends an empty string. Server 4.0 reads no
  key of a plugin's `extra` and sends none.

Left closed, each for its reason: `log.level` (the server log's four levels), the records of
`random` and `clock`, and records complete as they are (`money`, `organization`, `refusal`,
`header`).

A server serves components built for `1.0` up to its own minor version. A component built for a
newer minor version is refused with both versions in the message, before anything else is
checked, so that an export the server does not know yet is reported as a version to upgrade
to. The host's tests keep components built for `1.0.0` (`crates/server/plugins/tests/fixtures`)
and load them, so a later server cannot break the plugins already out there. A change beyond
that would be a new major version that the server serves alongside the old one for a while.

## Product plugins in the engine

A product's plugin is asked by the engine wherever its product is sold, granted or licensed.
Hooks are called outside the engine's write transactions, so a plugin may call `commerce` and
`store` from any of them. A hook that fails (a trap, a timeout, too many calls at once) fails
what asked it: the order is not placed, the grant or the token is refused for now, and the
caller sees an error; nothing is half done.

**`may-buy`** is asked before an order is placed (at checkout, through the payment channels)
and before a free trial starts, after the engine's own checks: the purchase carries what the
order buys (`kind`: `plan`, `upgrade`, `seats`, `codes` or `credits`, never `bill`, which is
paid without asking; `plan` for a trial) with its `quantity` (add-on seats or codes; 1
otherwise), the plan and its tier, the channel (of a trial, the channel of the auto-renewal
whose signing starts it; empty without one), the price the order would have (`0` and an empty
currency for a trial), the client, the `organization` (id and name) when the buyer is an
organization's holder and then `acting`, its payer, who buys for it; whether the buyer signs
auto-renewal with it (`auto-renew`), the coupon code the buyer entered when the server found
it valid (the price is after it), and the `language` of the buyer's page. A refusal stops it,
and the buyer reads its `message` as it is: on the purchase page, or as
`{"error": "refused", "reason": <code>, "message": ...}` from the mini program's API. Write
the message in the purchase's `language`.

**`adjust-grant`** is asked before every grant: an admin's (admin UI and CLI), a code's, a paid
order's (a store purchase is one: source `order`), a trial's and the plugin's own. The engine
takes from the answer only:

- `months` and `days`, each capped at what a plan may be (120 months, 3660 days); both `0`
  keeps the plan's length;
- `seats`, if changed and 1 to 50;
- `note`, at most 200 characters without control characters, kept in the audit record of the
  grant (`adjusted`).

The account, the plan, the tier, the source, the reference, and for an order's grant what the
order bought (`kind`, none for other grants) and how many (`quantity`, 1 otherwise) stay the
engine's. The time is of one unit: a store purchase of several units is granted the answered
time that many times over. A reference is the order's id in decimal for an order, the batch's
name for a code, the plugin's for its own grants and the mandate's number for a trial that
signing auto-renewal started; empty otherwise. No grant has the source `store`: a store's
purchase is an order.

**`licence-claims`** is asked when a token is signed for a device of an account that is
entitled now, with the entitlement the token licenses (`licence.entitlement`, as `commerce`
gives one): the account's own, or for a member with a seat its organization's, which
`licence.organization` then names. Each claim is a field of the token beside the engine's
(`account-api.md`, "Licence tokens"): its name 1 to 32 of `a-z`, `0-9` and `_`, not one of the
engine's fields, given once; its value JSON text; at most 16 fields and 2048 bytes in all. A
claim that breaks a rule is left out and logged; the others are signed.

**`redeem`** is asked when an account redeems a valid, unused code of the engine whose product
has the plugin, with the `language` of the page it is redeemed on: it may refuse it (the code
stays unused, and the account reads the message) or change its grant as `adjust-grant` may,
which is asked after it. **`redeem-foreign`** is asked for text that is no code of the engine
(`foreign-code`: the text, trimmed, 1 to 256 bytes; the account; the page's language): the
plugin of the device's product when an app redeems, otherwise each plugin that exports it in
the order of the product slugs, until one answers. Of its grant the engine takes the plan,
which must be a plan of its own product (another fails as the plugin failing), `months`,
`days`, `seats` and `note` as `adjust-grant` may change them, and the reference, cut to its
first 64 characters; it grants with the source `plugin`, after asking `adjust-grant`. It needs
no `allow_grant`: an account typed the code, and choosing the plugin for the product is the
operator's opt-in to the codes it accepts; `allow_grant` is for grants nobody asked for,
through `commerce`. A plugin keeps the codes it accepted in `store` (`store.add`) so that each
is used once. A refusal is shown as `code_refused` (`account-api.md`).

**`top-up-bonus`** is asked before a paid order of a credits plan (template T5) adds its credits,
outside the order's transaction: the top-up carries the account, the plan, the order, the credits
bought (the plan's list price) and what the buyer paid, in the order's currency. The engine adds
the bonus's `amount` with the credits in the same ledger entry, so the balance, its low notice
(a fifth of the last top-up) and the account's ledger see one top-up; it takes 0 up to the
credits bought, and the `note` (at most 200 characters without control characters) is kept with
the entry for the account and admins to read. A bonus is recorded in the audit log
(`credits.bonus`, actor `plugin`). It is part of the balance like the rest: spent on usage,
forfeited when the account is deleted, and taken back by a refund of the top-up with the
credits it came with, in proportion for a refund of part of the price. A top-up in
another currency than the account's adds nothing (an admin sees it), so it gets no bonus either.

**`commerce`** reads the product's entitlements and orders (newest first; `number` is the order's
number that the buyer and the payment channel see, `G` and digits and letters; `kind` and
`quantity` say what it bought as in a purchase, `refunded` what its refunds gave back, and
`paid-at` when it was paid). An entitlement
gives the plan and tier that run now, the end of all the time paid, whether the period that runs
is a trial, the seats, and the tier that follows when another one does (`next-tier`, with
`tier-until`, when the current one gives way, such as a smaller tier bought to run after a larger
one). Of a perpetual licence (`perpetual`) it gives the end of the update period
(`updates-until`): the end of the last time of the licence's tier or a higher one, which time of
a lower tier (a subscription beside the licence) never lengthens; and the licence's own tier
(`licence-tier`), which `tier` names only while no time of that tier or a higher one runs. With
`allow_grant`, `grant` grants a plan as an admin would (not a credits plan: credits are bought,
so `grant` answers `invalid`); it is idempotent by its non-empty `reference`: a second call
with a reference the plugin granted the account a plan of the product with before grants
nothing and returns the entitlement as it is, so a plugin may call again after a failure.
`set-seats` sets the base seats of an entitlement (1 to 50;
devices that hold a seat keep it) and `revoke` takes back what a paid order granted, as a full
refund without money does. What that refund changes beyond the order the account is told of as
after an admin's refund: an auto-renewal that the order's upgrade had moved to the higher plan
goes back to the plan before, with a mail and the mini program's notice. Each is recorded in
the account's audit log with the actor `plugin`, and `adjust-grant` is asked for `grant` too.
**`accounts`** gives an account's name, age, whether it has an email address, its language
(`zh` for accounts made in the mini program, `en` otherwise: the server keeps no language per
account) and, for an organization's holder, the organization's id and name. `get-storage`
gives what the account stores in files and open uploads (bytes), its quota (none: unlimited)
and where it comes from (an admin's, a tier of a product, the default, unlimited), whether it
is read-only, and its grace period:
why it runs (`quota`, `service`, `unfunded`), since when and until when (`docs/deployment.md`,
"Quotas"). Quotas and grace periods are the account's, across products, and the engine sends
their notices itself, so no event tells of them: a plugin reads them when it needs them, in
`may-buy`, on its pages or on an entitlement's events.

### Endpoints

`handle` serves two places:

| | Web (`surface = web`) | API (`surface = api`) |
| --- | --- | --- |
| URL | `/products/<slug>/x/<path>` | `/gono/v1/products/<slug>/x/<path>` |
| Methods | `GET`, `HEAD`, `POST` | any of `get`, `head`, `post`, `put`, `patch`, `delete` |
| `principal` | `visitor` with a web session, else `nobody` | `device` with an app password of the product (as on the account API), else `nobody` |
| `language` | the page's | `Accept-Language`'s, `en` or `zh` |
| Answers | pages, JSON, redirects, `404` | JSON, redirects; a page is `404` |

Only products of the configuration whose plugin exports `handle` have them. A request passes
`content-type`, `accept` and `user-agent`, never cookies or credentials; paths up to 512 bytes,
queries up to 2048 bytes and bodies up to 64 KiB. Every web `POST` carries the CSRF token of
the server's forms and comes from the server's own origin: the server checks both and takes the
token out of the body before the plugin sees it, so forms of a page need nothing of the plugin.
An API credential that fails is refused as on the account API; a device of another product
gets `403 {"error": "wrong_product"}`.

The server renders a page in the layout of the product's pages (its `site_name`, the account's
menu, the `_footer.md` part of `[pages]`), with the page's `status`:

- **Markdown** goes through the renderer of `[pages]`: HTML is shown as text, links go only to
  `https`, `http`, `mailto` and this server.
- **Links** (`button` with `link`) go to `x/...` (below the plugin's), to a path of this
  server, or to an `https://` URL; **forms** and `post` buttons only to `x/...`. Anything else
  is left out.
- **QR codes** are drawn by the server; **prices** show the list price struck through when it
  is higher in the same currency; **polls** reload the page once their `x/...` path answers
  `{"done": true}`, asked every `seconds` (at least 2), with a refresh for browsers without
  scripts.
- At most 200 blocks; the page's title is its heading and the tab's.

JSON must be JSON (the server answers `502 {"error": "plugin_failed"}` otherwise, and for a
plugin that fails); a redirect is `303 See Other` to `x/...`, a path of this server or, from
the web, an `https://` URL, and `404` to anything else. An answer of a later server (`other`)
is answered as a plugin that failed: `502` with an error page, or the JSON error
`plugin_failed`, and logged. Of a page, a block of a later server is left out and logged, a
button whose action is one is left out, a button style is drawn as `secondary`, a field kind
as `text` and a notice kind as `info`. A request's `surface` or `principal` of a later server
is one a plugin answers `not-found` to, or treats as `nobody`.

### Events

An event is queued in the same transaction as the change it tells of, for the product whose
plugin exports `on-event` (as `hooks` above says). The server notes which do when it loads its
plugins; a product without such a plugin gets none, and none are kept for it:

| Kind | When |
| --- | --- |
| `order-paid` | an order of the product was paid: what it bought (`kind`, `plan`, `quantity`), its price and channel |
| `order-refunded` | it was refunded, in full or in part: the refund's id, `amount`, `effect` (`full`: everything the order gave is taken back; `shrink`: its time shrinks in proportion; `keep`: it all stays, a refund of goodwill) and `origin` (`admin`, `channel` (in the channel's own console), `store`, `dispute` (a lost chargeback) or `plugin` (`commerce.revoke`)) |
| `entitlement-granted` | any grant, with `paid-until` and seats afterwards |
| `entitlement-ending` | the time paid ends within the renewal reminder's window (5 days), once per end; of a perpetual licence, its update period, or the time of a lower tier that runs after it |
| `entitlement-lapsed` | the time paid ended, once per end, within 7 days of it; of a perpetual licence the update period ended (or the time of a lower tier after it), and the licence stays |
| `device-registered`, `device-removed` | a device of the product joined or left the account |
| `account-deleting`, `account-deleted` | the account asked to be deleted, or was (to every listening product) |
| `mandate-created` | an auto-renewal of the product was signed, or automatic payment of bills (to the product with meters whose bills it pays, with `plan` `bills`) |
| `mandate-cancelled` | a signed auto-renewal or automatic payment of bills ended (cancelled by the account, at the channel, by the deletion of the account, or by the server; `plan` `bills` for bills) |
| `mandate-charge-failed` | a renewal charge, or the charge of a bill through automatic payment (`plan` `bills`), failed, with the channel's reason |
| `credits-low` | the account's prepaid credits of the product run low (below a fifth of its last top-up), once until the next top-up; to the product with meters whose credits they are (`balance`) |
| `bill-issued` | a monthly bill of metered usage was issued (`number`, `amount`, `due-at`); to the product with meters whose bill it is |
| `bill-overdue` | it was not paid by its due date (`number`, `amount`): the product's metered services fall to their free tier for the accounts whose usage that billing account pays (the account itself, or an organization's members); other products and entitlements keep theirs |
| `member-joined` | an account joined an organization holding the product (`invited`: with an invitation; `payer`: made its payer) |
| `member-left` | a member left such an organization (`left`, `removed` by the payer or an admin, `dissolved`) |
| `seat-assigned` | a member got a seat of the product (`assigned`), or a seat still assigned gives the product again after the organization renewed (`renewed`) |
| `seat-removed` | a member's seat of the product stopped giving it: `taken-back`, `left`, `removed`, `reduced` (the organization has fewer seats now), `lapsed` (its entitlement ended; the seat stays assigned), `dissolved` |
| `other` | an event of a later server, which `gono:commerce@1.0.0` has no case for: its `name` is the server's kind (`order.paid`, `seat.removed`, ...) and its `data` the facts as the server keeps them, a JSON object |

A member's or seat's reason of a later server comes as the reason's `other` case, with its
name; an effect or origin of a refund the same way (treat an unknown effect as `keep`).

The server delivers each event at least once, in
the order they happened for each account of a product: an event waits while an earlier one of
the same account is undelivered. An `on-event` that fails is tried again 30 seconds later, then
after twice as long each time, up to a day; an event still not taken 7 days after it happened
is dead. Dead events no longer hold back the account's later ones, and stay on the admin UI's
**Plugins** page until an admin tries them again (another 7 days from then) or drops them;
both are in the account's audit log. Several instances share the work: one delivers at a time
(the lease `events`), each event claimed by one.

An event's `id` stays the same when it is delivered again, so a plugin that must act once per
event keeps the ids it handled: `store.add` of a mark with an expiry. An event comes again only
until the server recorded that the plugin took it, which ends 7 days after it happened (14 when
an admin tries a dead event again), so a mark that expires 30 days after `event.at` covers every
redelivery and makes room for later marks within the store's 100 000 keys. The server cannot
skip such events itself: it knows that the plugin took an event only from the call returning,
which is what failed when it comes again.

**Organizations** (`docs/deployment.md`, "Organizations"; template T6). What an organization buys
belongs to an account of its own, its holder, so the hooks and events of its orders and grants
(`may-buy`, `adjust-grant`, `order-paid`, `entitlement-granted`, ...) carry the holder's account:
`accounts.get` names it `org-<id>-...` with its `organization`, a purchase names the
organization too, and `commerce` lists its entitlements and orders like any account's. A member
with a seat holds tokens as itself, so `licence-claims` is asked with the member's own account,
the organization's entitlement and the `organization`; `commerce.get-entitlement` of the
member's account gives only an entitlement of its own, since the organization's is the
holder's.

Members and seats are told with the member's account, not the holder's. `member-joined` and
`member-left` (a `member-event`: the organization's `organization` id and `name`, and the
`reason`) go to the plugin of every product the organization holds or held, running or not;
`seat-assigned` and `seat-removed` (a `seat-event`: also its `product` and `tier`) go to the
plugin of the seat's product. They follow the seat history (`docs/deployment.md`,
"Organizations"): a seat-assigned opens a period, a seat-removed closes it, so a seat whose
organization's entitlement lapses sends `seat-removed` with `lapsed` though it stays assigned,
and `seat-assigned` with `renewed` once the organization renews. Dissolving an organization
sends `seat-removed` for each seat and `member-left` for each member, the payer too. Creating an
organization tells nothing (it holds nothing yet), and a deleted account's seats and membership
end without events: `account-deleting` and `account-deleted` tell of it. The changes are in the
audit log as well (`organization.*`).

### Template T1

`templates/subscription-licence` is a product to copy: a plugin that adds token fields by tier,
a limit on paying ahead, a bonus on the first paid order, a signed webhook of every event, a
licence page and a status endpoint for the app, each turned on by a setting; a sample
configuration with tiers, plans, a trial and prices; and sample pages. Its README says how to
make it yours. It is built and tested with the repository, so it follows the server's version.

### Templates T2 to T6

`templates/perpetual-licence` (T2) sells a tier for good with months of updates, renewed at a
lower price; `templates/service-membership` (T3) sells this server's own services and storage
while a membership runs; `templates/storage-plans` (T4) sells storage by size;
`templates/metered-usage` (T5) sells usage, paid with prepaid credits or on monthly bills;
`templates/team-seats` (T6) sells seats to organizations, whose payer assigns them to members.
The engine does all five from the configuration. Each also has a sample plugin in `plugin/`,
optional, that shows the hooks its case needs, each rule off until a setting turns it on; the
template's `gono-cloud.toml` has the plugin and its settings commented out, and its README says
what the template does without it. They are built and tested with the
repository as T1's is (`crates/server/plugins/tests/templates/`).

| Template | Hooks | What the sample plugin adds |
| --- | --- | --- |
| T2 | `adjust-grant` | More months of updates for a holder that renews its licence's tier while its updates run (by `licence-tier` and `updates-until`), and for licences, renewals and upgrades paid during a launch. |
| T3 | `may-buy` | No membership bought or tried without a verified email address, since the notices of a lapse and of the files' cleanup go by mail. |
| T4 | `may-buy` | A smaller tier than the one running only in the last days of that tier's time (`tier-until`), with the tiers' sizes in its settings. |
| T5 | `on-event` | Signed alerts of `credits-low`, `bill-issued` and `bill-overdue` for the operator, with a line of text for a team chat. |
| T6 | `may-buy`, `on-event`, `licence-claims` | Organizations only, when set (`purchase.organization`); the organization's id and name in the tokens of members with a seat (`licence.organization`); a signed directory of members and seats for the app's own server. |

A plugin of a product with meters hears `credits-low`, `bill-issued` and `bill-overdue` of its
own credits and bills; an organization's grants and events carry its holder's account, its
members' and seats' events the member's ("Organizations" in [Events](#events)). A plugin of a
perpetual product sees the licence in its grants (`adjust-grant` gets the plan, whose kind the
configuration says, with the update period as its months) and in its events:
`entitlement-ending` and `entitlement-lapsed` then tell of the end of the time paid: the update
period, or the time of a lower tier that runs after it, never of the licence. An upgrade of a licence to a higher tier is an order of kind `upgrade` of the higher
plan, priced by the difference of the two plans' list prices: `may-buy` sees that amount, and
`adjust-grant` may change the new licence's update period as for any purchase.

What the hooks do not see, so the samples work around it: the configuration's tier ranks and
quotas (T4 keeps the tiers' sizes in its settings). A top-up of credits is no grant, so
`adjust-grant` never sees it; `top-up-bonus` may add to it.

## Imports and limits

| Limit | |
| --- | --- |
| Time | 5 seconds a call; a call's first `http.send` lengthens it to 30 seconds. A call over its time traps. |
| Memory | 64 MiB per instance; growing past it traps. |
| Calls at once | 32 across all plugins; a call waits up to 5 seconds for a slot, then fails as busy. |
| Output | Standard output and error are kept up to 16 KiB per call; the last 1 KiB goes into the log when a call traps. |
| `log` | 4 KiB a message. |
| `random` | 65 536 bytes a call. |
| `http` | HTTPS only, to `http_hosts`; 10 seconds; bodies up to 1 MiB both ways; at most 8 headers with secrets a request. |
| `store` | Keys 1 to 255 bytes, values up to 64 KiB, 100 000 keys per plugin (those that have not expired), `list-keys` up to 1000. |

A trap (a panic, a timeout, memory, a host error) fails that one call; the plugin's next call
runs in a fresh instance, and the server and other plugins carry on. Every call starts from a
fresh instance, so a plugin keeps nothing in memory between calls: what it must remember goes
into `store`.

**`http`.** The URL must be `https://` without user name or password, and its host (with the
port, unless it is 443) one of `http_hosts`. The plugin may not set `host`, `content-length`,
`transfer-encoding`, `connection` or `upgrade`. Redirects are followed to the same host and
scheme, at most five; a redirect elsewhere comes back as the answer. TLS trusts the Mozilla
roots (`webpki-roots`), not the system's; no proxy is used. Requests carry
`user-agent: gono-cloud/<version>` unless the plugin sets its own. A method of a later server
(`other`) is refused (`forbidden`). `send-with-secrets` sends the request with headers whose
values the host fills in: each `secret-header` names the header, a `prefix` (such as
`Bearer `) and a key of the configuration, which must be a secret (not a PEM file) of UTF-8
text without control characters; the header replaces one of the same name the plugin set.
An unknown key or another key is `forbidden`, and the request is not sent. The plugin never
reads the secret, as with `crypto`.

**`crypto`.** Private keys are PEM: PKCS#8 (RSA, P-256, Ed25519) or PKCS#1 (RSA). Convert a
SEC1 EC key (`BEGIN EC PRIVATE KEY`) with `openssl pkcs8 -topk8 -nocrypt -in key.pem -out
key.pk8.pem`. Public keys are SPKI or PKCS#1 PEM, or a certificate. Signatures: RSA PKCS#1 v1.5
and PSS with SHA-256, ECDSA P-256 with SHA-256 (DER or fixed `r || s`), Ed25519. `verify-chain`
checks a chain against roots of the configuration or the plugin's own, at a given time, and
returns the leaf's subject, issuer, serial, validity and public key. `keyed-digest` is for
older APIs that sign `data` followed by a shared key (WeChat Pay's API v2, `stringA&key=KEY`):
the plugin writes `...&key=` and the host appends the key's bytes and digests the whole with
MD5, or with HMAC-SHA256 keyed with the same key, so the key never enters the plugin.

**`store`.** Each plugin has its own keys (`payment:<id>` and `product:<slug>` never meet).
Expired keys read as missing, no longer count toward the 100 000, and the janitor deletes them.
`add` sets a key only if it is missing, for work done once; give such marks an expiry
([Events](#events)). A `put` or `add` of a new key beyond the limit answers `full`, and the
plugin decides what that means for its call.

## The SDK

`gono-plugin-sdk` (`crates/plugin-sdk`) generates the bindings with `wit-bindgen` and adds:

- the imports as modules: `context`, `log`, `clock`, `random`, `http`, `crypto`, `store`,
  `types`; `product::{accounts, commerce}` and `payment::wechat`;
- `payment::Channel` and `export_payment!`, with defaults for `supports`, receipts and
  mandates;
- `product::Product` and `export_product!`, with the defaults of the table above, and helpers
  for answers: `page`, `json`, `markdown`, `notice`. The macro exports every hook and `hooks`,
  which lists the hooks of `hooks: [...]` (by the names of `Product`'s functions), or all eight
  for `export_product!(Plugin)`;
- `payment::{json_answer, notified, header}` for notifications, and `report`, `method`,
  `transient` and `permanent` to build a report, a method and a failure with the other fields
  empty;
- `settings::<T>()` (the settings into a `serde` type), `now()`, and the log macros `debug!`,
  `info!`, `warn!`, `error!`;
- `encoding` (Base64, Base64url, hex), `form` (URL-encoded forms, `encode_value`), `money`
  (`28.80` to and from minor units) and `time` (RFC 3339 and plain times at an offset, written
  and read).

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
  names as the WIT's parameters, in kebab-case; `methods` takes the fields of its
  `method-request` (`client`, `language`, `currency`, `amount`, `purpose`) directly. Fields of
  records the WIT added for later servers (`extra`) and optional ones may be left out. Bodies
  are text, or `{"base64": "..."}` for bytes. A hook the plugin does not export (as `hooks`
  says) answers its default without running the plugin, as on the server.
- Outputs are JSON: a `result` as `{"ok": ...}` or `{"err": ...}`, a failed call (a trap, a
  timeout) as `{"call-error": "..."}`. `expect` matches when every field it names matches,
  arrays element by element, so it names only what the test is about.

The command prints each call's output and whether it matched, and exits with status 1 if any
did not. `crates/plugins/test-plugin/fixtures/notify.json` is a complete fixture, of the
host's test plugin: the host's own tests embed it as `builtin:test` (the `builtin-test` feature
of `gono-server-plugins`), the server's builds do not, so try it on its component file
(`target/plugins-wasm/wasm32-wasip2/release/gono_plugin_test_plugin.wasm` after a build).

## Store channels

A store channel sells through an app store (or the mini program's virtual payment): the store
takes the money, and the server takes the store's receipts. Such a plugin exports `receipts`,
says `supports().receipts`, offers no methods, and leaves `create`, `query`, `close` and
`refund` unsupported. `[payments.<id>.skus]` maps the store's product ids to a product and
plan ([deployment.md](deployment.md#store-channels)); the plugin returns the store's ids as
they are. A purchase is always an order of kind `plan` of the SKU's plan, never an upgrade:
the store charged its own price, so the server credits no time against it, and a SKU of a
higher tier runs at once with the lower tier's time after it.

The grant is the SKU's plan's length, as for any paid order, and the store's `expires` is kept
with the purchase, not followed. The server's time line is one per account and product across
every channel: a purchase adds its plan's time after the time already paid, a higher tier runs
first, a refund takes back exactly what its order added, and an upgrade or a renewal on the
server's own pages is priced by the plans. A grant cut to the store's dates would break each of
these for an account that also buys elsewhere. An offer of another length (a free trial, an
introductory month at a lower price) is a product id of its own in the store: report it as it
is and map it in `[payments.<id>.skus]` to a plan of that length. A subscription's renewals
come as transactions of their own, each of which adds its plan's time.

A `store-purchase` holds the store's product id (`sku`), its transaction id (`channel-ref`), the
first transaction of a subscription (`original-ref`), the `amount` paid for all its units, when
(`at`), how many units (`quantity`, 1 to 1000: the grant is the plan's length that many times),
until when a subscription's period runs (`expires`, kept, not followed), its `state`, its
`ownership`, the store's `environment`, the end of a billing grace period (`grace-until`), the
store's auto-renewal status (`auto-renew`), the store's offer (`offer`) and the account the
store's data names (`account`). The engine takes:

- `state`: `active`; `revoked` with when, why (`refunded`, `chargeback`, `sharing-ended`) and,
  for a partial refund, the `amount` given back. A full revocation takes back what the
  purchase gave with a full refund (origin `store`); a partial one leaves it in force and is
  noted in the audit log (`store.partial_refund`) for the admin. `reinstated` (a refund the
  store reversed) grants the purchase again with a new order.
- `ownership`: `purchased`, or `family-shared` (a member of the buyer's family shares it):
  granted, but booked at 0, since the money is the buyer's.
- `environment`: `production`, or `sandbox`, taken only with `sandbox = true` for the channel
  ([Configuration](#configuration)).
- `grace-until`, `auto-renew` and `offer` are kept by the plugin's report only: server 4.0 does
  not act on them.

A state, ownership or environment of a later server (`other`) is not taken (`unsupported`,
logged).

A store notification names no account the server knows: its purchase goes to the account whose
receipt started the subscription (`original-ref`). Where the store carries an id that the app
set when the buyer paid (Apple's `appAccountToken`, Google Play's obfuscated account id), the
plugin may read the account from it into `account`; the server uses it only for a subscription
no receipt has named an account for yet, and only if such an account exists. A receipt's
account and the account that started the subscription come first.

`crates/plugins/example-store` is one to start from. It speaks to a made-up store whose API
has the usual shape: the app sends its receipt, the plugin asks the store to verify it, the
store answers with the transactions it proves, signed; the store's notifications report
renewals and refunds later, signed the same way. It is not built in: build it, check it and
configure it as a file.

```sh
cargo build --release --target wasm32-wasip2 -p gono-plugin-example-store
gono-cloud plugin check target/wasm32-wasip2/release/gono_plugin_example_store.wasm
```

```toml
[payments.example-store]
plugin = "plugins/gono_plugin_example_store.wasm"
plugin_sha256 = "..."                      # what plugin check printed
currencies = ["CNY"]
http_hosts = ["store.example.com"]
[payments.example-store.settings]
api = "https://store.example.com"
app = "com.example.app"
[payments.example-store.keys]
store = "keys/example-store.key"          # the secret the store and the server share
[payments.example-store.skus]
"com.example.app.pro.year" = { product = "example-app", plan = "pro-year" }
```

Walking through it:

1. **`receipt`** gets the body the device sent (`content-type`, the bytes) and the account.
   The example sends `{"app", "receipt": <Base64>}` to `<api>/v1/receipts/verify`, signs the
   body with `crypto.hmac-sha256` under key `store`, and checks the answer's signature before
   reading it. An invalid receipt is a `refusal` (`invalid_receipt` and the store's reason),
   which the device gets as `422`. A transaction bought for another account
   (`account_token`) is left out.
2. Each transaction becomes a `store-purchase`: the store's product id as `sku`, its
   transaction id, the original transaction's id for a subscription's renewals, the price,
   when it was bought, its units, until when it runs, whether it was revoked (when, why, and
   how much of a partial refund) or reinstated, whether it is family-shared or of the store's
   sandbox, and the account its `account_token` names.
3. **`notification`** checks the store's signature (`x-signature`) and turns `PURCHASED`,
   `RENEWED`, `REVOKED` and `REINSTATED` into purchases; anything that does not verify is
   answered `401` and yields nothing. The server gives a renewal to the account whose receipt
   started the subscription (or, before any receipt, to the account its `account_token`
   names), and takes back a revoked purchase with a full refund.
4. **The fixture** `crates/plugins/example-store/fixtures/example-store.json` records the
   store's answers (signed with the fixture's own `store.key`) and runs every call:

```sh
gono-cloud plugin test target/wasm32-wasip2/release/gono_plugin_example_store.wasm \
    crates/plugins/example-store/fixtures/example-store.json
```

A real store differs in its API and in how it signs (Huawei IAP signs with RSA and its public
key, Apple with a JWS chain to its root, which `crypto.verify-chain` checks); the plugin's
shape, the server's routes and `[payments.<id>.skus]` stay the same.

## Operating

- `gono-cloud plugin check <file|builtin:name>`: what a component is and whether it loads.
- `gono-cloud config check` loads every plugin of `[payments.<id>]` and `[products.<slug>]` as
  `serve` would and lists each with its version and hash, and a product plugin's exports and
  hosts.
- `serve` loads them at start and refuses to start if one fails (a wrong hash, a wrong world,
  a missing key file).
- `gono-cloud plugin reload` checks the plugins of the configuration file and asks the running
  server to load them again (through the database, within 5 seconds); `kill -HUP` does the
  same. The server re-reads the plugins' fields only (`[payments]`, and `plugin`,
  `plugin_sha256`, `allow_grant`, `http_hosts`, `keys` and `settings` of `[products]`; a
  product's plans and prices need a restart), and replaces the plugins all at once: if one
  fails to load, the running ones stay and the log says why.
- The admin UI's **Plugins** page (shown while plugins are loaded) lists them with their world,
  version, hash and exports; the events waiting and the dead ones, with their tries and last
  error, to try again or drop; and which instance holds each periodic job.
- The log tags each plugin's lines with `plugin=<id>` under the target `gono::plugin`, and
  records every call that traps, times out or is refused.

The server's Cargo feature `plugins` (on by default) carries the WebAssembly runtime. Built
without it (`--no-default-features`), the binary is smaller and builds faster; `plugin check`
and `plugin test` say plugins are not supported, and a configuration with `[payments.<id>]`
or a product `plugin` does not start.
