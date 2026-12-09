# Template T4: storage plans

A cloud drive sells storage by size: plans of 50 GB, 200 GB or 1 TB by the month or the year, on
top of what every account stores for free. Buyers pay on the account pages (or in the WeChat mini
program) and redeem activation codes; the quota holds at once. The engine does all of it from the
configuration; an optional plugin keeps a smaller plan from being taken for a switch while a
larger one runs.

```text
storage-plans/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-drive/        # its public pages ([pages]): home, purchase text, footer
  plugin/                # an optional product plugin (Rust, wasm32-wasip2)
```

## How the quota works

- **One quota per account** covers everything it stores: the web files, WebDAV and the Nextcloud
  apps, S3 objects, and unfinished uploads (Nextcloud chunks, S3 multipart parts).
- **The quota** is the largest `quota` of the tiers the account's plans run now, or
  `[quota] default` when that is larger or no plan runs. An admin can give an account a quota of
  its own (the user page of the admin UI, or `gono-cloud quota set`), which wins over both.
- **Writes over the quota** are refused before data is accepted: `507 Insufficient Storage` for
  WebDAV and the Nextcloud apps, `QuotaExceeded` (403) for S3, a message in the web file UI.
  Reading, downloading, moving and deleting always work.
- **When a plan ends** (or an account moves to a smaller tier) and the account stores more than its
  quota, it becomes read-only and its grace period starts (`[quota] grace_days`, a year by
  default). Its user is told by mail when it starts, after 30 and 90 days, then monthly, and 30, 7
  and 1 days before it ends; the account page and the mini program show it too. Renewing, or
  deleting enough, ends it.
- **Nothing is deleted on its own.** Once a grace period ended, an admin runs
  `gono-cloud quota cleanup`, which lists what is beyond the quota (unfinished uploads first,
  then the least recently modified files) and deletes it only with `--yes`, telling the account by
  mail.
- **The file services** (web files, WebDAV, S3) are each account's switches: accounts start
  without services, and an admin turns them on for the accounts that may use the drive
  (`gono-cloud user services <name> --enable files,webdav,s3`, or the admin UI). Such an account
  stores `[quota] default` for free, and a plan raises its quota. The product grants no services,
  so a lapse never closes the files: the account only becomes read-only over its quota. To let
  only paying accounts reach their files, add `services = ["files", "webdav", "s3"]` to the
  product instead: a lapse then closes them, the files stay for the same grace period with the
  same notices, and a cleanup may then delete all of them.

`docs/deployment.md` ("Quotas") has the details, and `gono-cloud quota show <account>` what an
account stores and where its quota comes from.

## What the plugin adds

The plugin in `plugin/` is optional. Without it the template works as described above: an
account may buy any plan at any time, and a smaller plan bought while a larger one runs starts
when the larger one ends. With it, `may-buy` checks each purchase first, its rule off until its
settings are set in `[products.my-drive.settings]`:

| Setting | What it does |
| --- | --- |
| `sizes_gb` | The size of each tier in GB, by the tier's id. An account whose larger tier runs cannot buy a plan of a smaller one (`smaller-size`) until the last `smaller_window_days` days of the larger tier's time; the refusal says from when. Buyers who take a smaller plan for a switch would pay for months that start only later, and find the account read-only then if it stores more than the smaller size; near the end it is the renewal it is meant to be. The same size (another period) and larger sizes (upgrades) are never held back, nor tiers it does not list. |
| `smaller_window_days` | Those last days; 0 to wait for the end itself. |

`may-buy` gets the tier of the plan bought, and the account's entitlement the tier that runs and,
when a smaller tier bought before waits behind it, when it gives way (`tier-until`): the window
is that of the larger tier's own time. The sizes are the plugin's own setting because a plugin
reads neither tier ranks nor quotas: keep them in step with the tiers' `quota`. The engine keeps
quotas and grace periods with its own notices; a plugin with rules of its own on them reads what
an account stores, its quota and its grace period with `accounts.get-storage`. The plugin keeps
no state.

To use it, build it and check what it exports:

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2        # in plugin/, after step 6 below
gono-cloud plugin check target/wasm32-wasip2/release/my_drive.wasm
```

Copy the `.wasm` next to the configuration (`plugins/my-drive.wasm`), and uncomment `plugin`,
`plugin_sha256` (the SHA-256 that `plugin check` printed) and the settings in `gono-cloud.toml`.
`gono-cloud config check` shows the plugin and its hook; `gono-cloud plugin reload` (or SIGHUP)
loads a new build without a restart. The plugin's tests run natively (`cargo test`); the server's
repository loads the built component with fake services in
`crates/server/plugins/tests/templates/`.

## Making it yours

1. Copy the directory out of the repository and rename the product: `my-drive` in
   `gono-cloud.toml`, the folder `pages/my-drive` and the links in its pages.
2. Choose the sizes: a tier per size with its `quota` and a `rank` (higher is more, so a move to a
   larger tier is an upgrade), and plans of those tiers by the month or the year.
3. Set `[quota] default` to what an account without a plan may store, or leave it out to let such
   accounts store without a limit, and `grace_days` to how long a lapsed account keeps its files.
4. Set the prices in `[products.my-drive.sale.prices.<currency>]` and the payment channels of the
   server (`[payments.*]`, `docs/deployment.md`). Mail (`[smtp]`) is needed for the notices of
   grace periods.
5. Add the tables of `gono-cloud.toml` to the server's configuration and the pages to
   `[pages] dir`. `gono-cloud config check` shows the quota settings and the product.
6. To use the plugin, give it a `plugin/Cargo.toml` of its own, under your crate's name. The one
   here takes its version, edition, dependencies and lints from this repository's workspace,
   which a copy does not have; the SDK is not on crates.io and comes from the server's release:

   ```toml
   [package]
   name = "my-drive"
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

   Give `sizes_gb` your tiers' sizes.

For more rules (a webhook of every event, a first-order bonus), the plugin of
[subscription-licence](../subscription-licence/) (T1) shows how; its hooks combine with this one's
in one plugin.
