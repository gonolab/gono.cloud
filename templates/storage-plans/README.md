# Template T4: storage plans

A cloud drive sells storage by size: plans of 50 GB, 200 GB or 1 TB by the month or the year, on
top of what every account stores for free. Buyers pay on the account pages (or in the WeChat mini
program) and redeem activation codes; the quota holds at once. The engine does all of it from the
configuration, so this template has no plugin.

```text
storage-plans/
  gono-cloud.toml        # the tables to add to the server's configuration
  pages/my-drive/        # its public pages ([pages]): home, purchase text, footer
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

A product plugin is optional: to add rules (a webhook on every order, a first-order bonus), start
from the plugin of [subscription-licence](../subscription-licence/) and point `plugin` at it.
