# Deploying Gono Cloud

This guide installs the Gono Cloud server as a system service, puts it behind a reverse proxy
and covers the day-to-day operation: accounts, logs, upgrades, backups, `rescan` and
uninstalling. The reverse proxy itself is described in [reverse-proxy.md](reverse-proxy.md).

Release builds and the install script are for Linux. The server builds and runs on macOS
from source for development (see `CONTRIBUTING.md`), but there are no macOS releases.

## Requirements

| | |
|---|---|
| **Linux** | x86_64 or aarch64, any distribution: the binary is statically linked (musl) and needs no C library, so glibc-based and musl-based systems (Alpine) work alike. The install script and the unit need systemd; systemd 247 or newer applies every hardening option of the unit, older versions ignore some of them with a warning. Without systemd, run the binary from the archive with your own service manager ([Installing by hand](#installing-by-hand)). |
| **Reverse proxy** | nginx or Caddy on the same host, terminating HTTPS for a domain name. Gono Cloud has no TLS of its own and listens on `127.0.0.1:16102`. |
| **Storage** | A local file system for the database and the data directory; the data directory must be a single file system. A case-sensitive file system (ext4, XFS, Btrfs) is recommended: on a case-insensitive one, `Report.pdf` and `report.pdf` cannot coexist. Keep the SQLite database off network file systems. |
| **Database** | SQLite, built in: nothing to install. Or MySQL 5.7.44 or later, on this host or another ([Choosing the database](#choosing-the-database)). |

## Installing with the install script

Every server release on the [releases page](https://github.com/gonolab/gono.cloud/releases)
has a `cloud.server.sh` that installs that release. `https://gono.dev/cloud.server.sh`
redirects to the one of the newest server release
(`https://github.com/gonolab/gono.cloud/releases/latest/download/cloud.server.sh`). Download
it, read it if you like, and run it as root with the public address of the server:

```sh
curl -fsSLo cloud.server.sh https://gono.dev/cloud.server.sh
sudo sh cloud.server.sh --base-url https://cloud.example.com
```

To install a particular release, take its script instead
(`https://github.com/gonolab/gono.cloud/releases/download/server-v4.0.1/cloud.server.sh`) or
pass `--version`. Release 1.0.0 also carries the same script under its original name,
`install.sh`.

The script:

1. downloads the archive for this machine and `SHA256SUMS` from the same release and stops if
   the checksum does not match;
2. creates the system user `gono-cloud` (no login shell, no home directory) and the
   directories;
3. installs the binary to `/usr/local/bin/gono-cloud`;
4. writes `/etc/gono-cloud/config.toml` from `config.example.toml` with your `--base-url` and
   absolute paths, and validates it;
5. runs `gono-cloud init` as the service user, which creates the database and the first admin
   account and asks for its web login password;
6. installs the systemd unit, enables and starts it, and waits
   until the server answers on `http://127.0.0.1:16102/healthz`.

It never overwrites an existing configuration, database or data directory. Steps 4 and 5 only
run on a fresh install; if the script stops halfway, fix the cause and run it again.

Options for a fresh install:

| Option | Meaning |
|---|---|
| `--base-url URL` | Public origin, exactly as users type it: `https://cloud.example.com`, no path. Required. |
| `--admin NAME` | Username of the first admin account (default `admin`). |
| `--admin-password-stdin` | Read the admin's password from standard input instead of the terminal, for automated installs: `printf '%s\n' "$PASSWORD" \| sudo sh cloud.server.sh ... --admin-password-stdin`. |
| `--data-dir DIR` | Keep the users' files in `DIR` instead of `/var/lib/gono-cloud/data`. The directory must be new or empty. On Linux the script adds a systemd drop-in that lets the service write it. |
| `--no-start` | Install everything but do not start the service. |
| `--archive FILE` | Install a downloaded archive instead of downloading one (offline installs). `SHA256SUMS` must be next to it, or name it with `--checksums FILE`. |
| `--version VERSION` | Install another release than the one the script came from. |

`sh cloud.server.sh --help` lists every option.

### Verifying a download yourself

The install script checks the archive against `SHA256SUMS`. To check the release files by
hand, and that they were built by this repository's release workflow:

```sh
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify gono-cloud-4.0.1-x86_64-unknown-linux-musl.tar.gz --repo gonolab/gono.cloud
```

### Paths

| | |
|---|---|
| Binary | `/usr/local/bin/gono-cloud` |
| Configuration | `/etc/gono-cloud/config.toml` |
| Database | `/var/lib/gono-cloud/gono-cloud.db` (SQLite) |
| Files | `/var/lib/gono-cloud/data/` |
| Database backups of upgrades | `/var/lib/gono-cloud/backups/` |
| Logs | the journal: `journalctl -u gono-cloud` |
| Service | `/etc/systemd/system/gono-cloud.service` |
| Service user and group | `gono-cloud` |

The configuration is owned by root and readable by the service group (`0640`); the service only
reads it. The database and the files belong to the service user and are not readable by other
users.

## Installing by hand

The release archive contains everything the script uses. On Linux:

```sh
tar -xzf gono-cloud-4.0.1-x86_64-unknown-linux-musl.tar.gz
cd gono-cloud-4.0.1-x86_64-unknown-linux-musl

sudo useradd --system --user-group --home-dir /var/lib/gono-cloud --no-create-home \
  --shell /usr/sbin/nologin gono-cloud
sudo install -m 0755 gono-cloud /usr/local/bin/gono-cloud
sudo install -d -m 0750 -o root -g gono-cloud /etc/gono-cloud
sudo install -d -m 0750 -o gono-cloud -g gono-cloud /var/lib/gono-cloud

# Set base_url, and absolute paths: data_dir = "/var/lib/gono-cloud/data",
# path = "/var/lib/gono-cloud/gono-cloud.db".
sudo install -m 0640 -o root -g gono-cloud config.example.toml /etc/gono-cloud/config.toml
sudoedit /etc/gono-cloud/config.toml
sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml config check

sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml init --admin admin

sudo install -m 0644 systemd/gono-cloud.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now gono-cloud
```

The unit expects exactly these paths. To use others, override them in a drop-in (see
[Service management](#service-management)) rather than editing the unit, which upgrades replace.

On a system without systemd (Alpine with OpenRC, a container), skip the unit: create the user,
directories and configuration the same way (on Alpine:
`addgroup -S gono-cloud && adduser -S -D -H -G gono-cloud gono-cloud`) and let the
service manager run `gono-cloud --config /etc/gono-cloud/config.toml serve` as `gono-cloud`. It
logs to standard output and stops cleanly on SIGTERM within 30 seconds.

## Choosing the database

The database holds the accounts, app passwords and sessions, the metadata of the files (ids,
ETags, favorites, dead properties, locks, S3 metadata), the device directory and the audit log.
The files themselves are always in the data directory. `[db] backend` chooses where the
database lives:

- **SQLite** (`backend = "sqlite"`, the default): built into the binary, one file
  (`db.path`) next to the data. There is nothing to set up or administer, and it is the right
  choice for most installations. Everything else in this guide assumes it.
- **MySQL 5.7.44 or later** (`backend = "mysql"`): for operators who run MySQL already, want
  the metadata on a database server of its own, or back it up with their database tooling.
  The tables are InnoDB with utf8mb4. MariaDB is not supported.

Both behave the same: paths compare byte for byte (`Report.pdf`, `report.pdf` and
`report.pdf ` with a trailing space are three files), paths have at most 4096 bytes, ids are
never handed out again, and one writer at a time changes the database, the server and the
command line together. There is no tool that moves an installation from one backend to the
other: choose before `gono-cloud init`.

### Setting up MySQL

1. Create an empty database with the utf8mb4 character set, and an account that may use it,
   in the `mysql` client as an administrator:

   ```sql
   CREATE DATABASE gono_cloud CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;
   CREATE USER 'gono'@'127.0.0.1' IDENTIFIED BY '<password>';
   GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, ALTER, INDEX, DROP, REFERENCES
     ON gono_cloud.* TO 'gono'@'127.0.0.1';
   ```

   The schema changes need `CREATE`, `ALTER`, `INDEX`, `DROP` and `REFERENCES`; the account
   needs nothing outside its database. Use the host the server connects from instead of
   `127.0.0.1` for a database on another host.
2. Put the password into a file that only the service can read, as its first line:

   ```sh
   sudo install -m 0640 -o root -g gono-cloud /dev/null /etc/gono-cloud/mysql-password
   sudoedit /etc/gono-cloud/mysql-password
   ```

3. In `/etc/gono-cloud/config.toml`, replace `path` in `[db]`:

   ```toml
   [db]
   backend = "mysql"
   url = "mysql://gono@127.0.0.1:3306/gono_cloud"
   password_file = "/etc/gono-cloud/mysql-password"
   ```

   The URL never contains the password (`config check` refuses one). For a database on another
   host, require TLS: `?ssl-mode=verify_identity`, with `&ssl-ca=/etc/gono-cloud/mysql-ca.pem`
   for a private CA; `config check` warns about a remote database without it. By default
   (`ssl-mode=preferred`) the connection uses TLS when the server offers it.
4. Run `gono-cloud init` as the service user, which creates the tables in the empty database
   and the first admin account, and start the service.

With the install script, install with `--no-start`: it writes the configuration and runs
`init` on SQLite. Delete the SQLite files it created (`/var/lib/gono-cloud/gono-cloud.db*`),
follow the steps above, and start the service with `sudo systemctl start gono-cloud`. Upgrades
with the install script work as with SQLite, except that it does not back up a MySQL database:
do that yourself first ([Backup and restore](#backup-and-restore)).

`init` creates Gono Cloud's tables next to any others the database holds, but refuses, without
changing anything, a database where a table or constraint already takes a name of Gono Cloud's
schema; `serve` and the other commands refuse a database without Gono Cloud's tables, so that
a typo in `db.url` never starts from an empty database. The size the admin pages show is that
of Gono Cloud's tables. At every start the server also refuses, with a message that says what
to change: MySQL older than 5.7.44, a database whose default character set is not utf8mb4,
tables that are not InnoDB, InnoDB without index keys of 3072 bytes (keep
`innodb_default_row_format = DYNAMIC`, the default), and binary logging with
`binlog_format = STATEMENT` (`ROW`, the default, and `MIXED` work). Gono Cloud's connections
set what they need themselves (strict mode, `READ COMMITTED` isolation, UTC, utf8mb4); the
defaults of the MySQL server's configuration need no changes.

**MySQL 8.0 and later** authenticate accounts with `caching_sha2_password` by default. Without
TLS, that needs an RSA key exchange, which Gono Cloud does not include, so the connection must
use TLS: the default `ssl-mode=preferred` does when the server offers TLS (MySQL 8 does out of
the box), and `ssl-mode=required` or `verify_identity` insist on it. Where the server still
offers it, an account `IDENTIFIED WITH mysql_native_password` works without TLS.

**Some builds of MySQL 5.7**, among them the official `mysql:5.7` Docker image (linked with
OpenSSL 1.0.2), offer TLS only without elliptic-curve key exchange, which Gono Cloud's TLS
library does not support. They offer TLS out of the box, so with the default
`ssl-mode=preferred` every connection fails with `received fatal alert: HandshakeFailure`. For
a database on the same host, add `?ssl-mode=disabled` to `db.url`. For one on another host,
use a MySQL 5.7 linked with a newer OpenSSL, such as Percona Server for MySQL 5.7, or MySQL 8.

## The first admin account

`gono-cloud init` creates the database, the data directory layout and one account with the
admin flag. Its web login password (at least 8 characters) is used in the browser only: for the
web file UI, the Login Flow consent page and the web admin UI. `init` refuses to run against a
database that already has accounts.

To connect the first device, enter the server address (`https://cloud.example.com`) in a
Nextcloud client. The client opens the browser, you sign in with the web login password and
approve the device, and the server creates an app password for that device. Each device gets its
own app password, which you can revoke on its own.

## The browser

Opening `https://cloud.example.com/` in a browser leads to the **web file UI** at
`/apps/files/`. Every user signs in there with their web login password and can browse, search,
preview, upload (drag and drop, folders, large files in resumable chunks), download (folders as
`.zip`), create folders, rename, move, delete and mark favorites. The **account page**
(`/account/`, "Account" in the masthead) has a tab for the account, one for each service a
user sets up there, and tabs for what it buys:

| Tab | What it shows |
|---|---|
| Overview (`/account/`) | The account's services, on or off, each linked to where it is used; its ways to sign in (the web login password, the WeChat of the mini program and Google and GitHub accounts: "WeChat" and "Google and GitHub sign-in" below), its email address ("Email" below), two-step verification, the display name and the web login password. Every account has it, with or without services. |
| WebDAV (`/account/webdav`) | The server and WebDAV addresses clients connect to, and the user's app passwords, to create or revoke, for example for Finder, Windows Explorer or rclone. |
| S3 (`/account/s3`) | The user's buckets and access keys ([s3.md](s3.md)). |
| Direct connections (`/account/direct`) | The devices registered for remote access ("Remote access" below). |
| Relay (`/account/relay`) | The relay's address, whether it carries the account's devices at full speed (the relay service) or only at the limited rate (direct connections alone), the devices connected to it now and the sessions they reported. It needs direct connections, which admit the devices to the relay already. |
| Products (`/account/products`) | The licence-only products ([Products](#products)): the account's subscription, its seats and the devices signed in, each with "Remove", which signs the device out and frees its seat ("Licences" below), and the account's orders. Listed only while the server issues licences; it needs no service. |
| Billing (`/account/billing`) | Metered usage: the account's credits or postpaid terms, its usage, its bills and the ledger ("Metered usage" below). Listed only while a product has meters; it needs no service. |
| Organization (`/account/organization`) | The organization the account belongs to or pays for: its members and seats, and for the payer its purchases, orders and bills ("Organizations" below). Listed only while a product is sold to organizations or has meters; it needs no service. |

The forms of the overview that change how the account signs in or is recovered (binding and
unbinding WeChat, Google or GitHub, adding, replacing and removing the email address, two-step
verification) ask the user to confirm it is them first: they take the web login password, or a
fresh sign-in with a bound Google or GitHub account, and once it was right, the same browser can
use them without it for 5 minutes (`/account/confirm` confirms ahead).
Unbinding opens a page that says what it does. An account keeps at least one way to sign in:
the last third-party identity of an account without a web login password cannot be unbound
until the account has a password.

The tabs of the services are listed for every account. A tab whose service the account lacks
says so and that an administrator turns it on ("Managing accounts" below), and its forms are
refused; one whose feature this server does not offer (the S3 API, or remote access for Direct
connections and Relay) says that instead. Products, Billing and Organization are listed only
while the server offers what they show. Without
the files service the masthead has no search box and its logo leads to the account page. The
pages work without JavaScript; with it, uploads and the theme switch need no page reloads. They
follow the browser's language (English or Chinese) and its light or dark mode.

Changes made in the browser are the same WebDAV operations the clients use, so the apps see
them at once (notify_push included). Deleting is permanent: there is no trash bin. Files are
never opened as web pages: downloads are attachments, and only images, video, audio and text are
previewed. App passwords cannot sign in to the browser, and the browser session cannot be used
for WebDAV.

The **web admin UI** at `https://cloud.example.com/manage/` (`admin.path`) shows this server
and manages accounts and app passwords. Only accounts with the admin flag can sign in; for them,
the file UI links to it. The configuration written by the install script of 1.0 to 1.2 sets
`path = "/gono-admin"`, so the admin UI stays there until that line is changed or removed.
Consider limiting the path to a VPN or office network in the reverse proxy
([examples](reverse-proxy.md)).

Both are on by default. To turn one off, set `enabled = false` in the `[files_ui]` or `[admin]`
section of the configuration and restart the service.

## Managing accounts

The command line manages accounts and app passwords directly in the database. Run it as the
service user, so that every file it creates belongs to the service:

```sh
sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml user list
```

A shell alias saves typing:

```sh
alias gono='sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml'
gono user add alice --display-name "Alice Example"
gono user promote alice
gono app-password add alice --label "Alice's laptop"
```

Accounts start without services, the first admin's too: a new account can sign in to its
account page, change its password and display name, add an email address ("Email" below) and
set up two-step verification, and nothing else until an admin turns its services on:

| Service | What it allows |
|---|---|
| `files` | The web file UI at `/apps/files/`. |
| `webdav` | WebDAV and everything else Nextcloud clients use: Login Flow v2, OCS, chunked uploads, notify_push and direct links. |
| `s3` | The S3 API with the account's access keys, and anonymous reads of its public buckets. |
| `direct` | Remote access for devices: registering them, finding the account's other devices and their addresses, pairing, and the relay at a limited rate, enough to set up direct connections. |
| `relay` | The relay at the full rate, for devices that cannot connect directly. Needs `direct`, which it turns on. |

```sh
gono user services alice --enable webdav,files
gono user services alice --enable all --disable s3
```

The admin UI switches them too, on the page of each account (`/manage/users/<name>`), an
admin's own included. A running server applies a change to the next request; open control
channels and relay connections follow at once after a change in the admin UI, and within 30
seconds after one made with the command line.

An account may also use a service it is **granted**. An entitlement grants services while its time
runs ([Service grants](#service-grants)), and metered usage grants the services of a product with
meters while the account's credits or postpaid terms of that product pay for them ("Metered
usage"); an overdue bill takes that product's metered grant down to the free tier and leaves what
entitlements and other products grant. An admin's
switch always holds, whatever the account owes. The switches stay the admin's and never record a
grant: `user services` and the admin UI show and change them, and show beside each service which
entitlement grants it.

Run as root (`sudo gono-cloud ...`), the commands refuse to touch an installation that belongs to
the service user: files they would create, such as the database's write-ahead log or a new
user's directories, would belong to root and could no longer be written by the server.

| Command | Purpose |
|---|---|
| `user add NAME [--display-name NAME] [--admin]` | Create an account; asks for its web login password. |
| `user list` | List the accounts. |
| `user set-password NAME` | Set a new web login password; ends the user's browser sessions. |
| `user set-display-name NAME DISPLAY_NAME` | Change the name clients show. |
| `user promote NAME`, `user demote NAME` | Grant or withdraw access to the admin UI. |
| `user services NAME [--enable LIST] [--disable LIST]` | Show or switch the services of an account (see below). |
| `user disable NAME`, `user enable NAME` | Block or allow signing in; disabling stops the user's app passwords too. |
| `user delete NAME` | Delete the account; its files move to `data/deleted/`, which erases them after `storage.deleted_retention_days` ("Deleted accounts" below). The name of an account that registered devices for remote access cannot be given to a new account afterwards, and its revoked devices stay revoked. |
| `app-password add NAME --label LABEL [--scope ...] [--expires-in-days N]` | Create an app password, shown once. |
| `app-password list NAME`, `app-password delete NAME ID` | List or revoke app passwords. |
| `user reset-two-factor NAME` | Turn the user's two-step verification off (a lost phone without recovery codes). |
| `user billing NAME` | List the account's billing accounts of metered usage, one per product with meters: currency, credits, prepaid or postpaid with its cap, whether it is limited, and its bills to be paid ("Metered usage"). |
| `user identities NAME` | List the third-party identities the user signs in with (WeChat, Google, GitHub), with when they were bound and last used; never the provider's id of the user. |
| `user unlink NAME PROVIDER` | Unbind the user's identity of `wechat` (or `google`, `github`); unbinding WeChat signs its mini program out. The only way in of an account without a web login password is kept: set a password first. |
| `device list NAME`, `device revoke NAME ENDPOINT_ID` | List or revoke the devices registered for remote access ("Remote access"). |

At least one enabled admin always remains: disabling, demoting or deleting the last one is
refused. `gono-cloud <command> --help` explains every command and option.

### Deleted accounts

An administrator deletes an account with `user delete` or in the admin UI, at once. An account
made by a sign-up (WeChat, Google, GitHub), with or without a web login password, and any
account without one, may also ask for its own deletion on the account page or in the mini
program, after confirming it is its user; admins and the accounts an admin or the CLI made with
a password may not. Such an account is disabled at once; signing in within 7 days, with a bound
identity or the password, leads to a page that undoes it; then the server deletes it as an
administrator would. If by then a bill issued in those days is unpaid, or the account pays for
an organization, the deletion waits another 7 days (audited as `account.deletion_postponed`)
and the account is told by mail to sign in, undo the request, settle and ask again. What goes
and what stays:

| What | When it goes |
|---|---|
| The account, its sessions, app passwords, identities, email address, devices, entitlements, licences and file metadata | With the account. |
| Its files | Moved to `data/deleted/<id>-<username>-<time>/` with the account, erased after `storage.deleted_retention_days` (7 by default, at most 3650; 0 erases them at the next cleanup pass, within 10 minutes). |
| Its audit records | 180 days after each was written, as for any account: network logs must be kept for six months (Cybersecurity Law of the PRC, art. 21). `account.deleted` records the username they belonged to and how the account was made. |
| Its orders, their refunds and coupon uses | Kept without the account, under a random negative ID, for `[billing] retention_years` after their last change (10 by default, 1 to 30): transaction records must be kept at least three years (E-Commerce Law of the PRC, art. 31), and the books longer. |
| Its credits ledger, usage charges and bills ("Metered usage") | The same: kept without the account for `[billing] retention_years`. The credits left are forfeited with an entry of the ledger, and the open bill of the month is void. |
| Its username | Never given to another account if it registered devices for remote access, free otherwise. Revoked device keys stay revoked. |

```toml
[storage]
data_dir = "/var/lib/gono-cloud/data"
deleted_retention_days = 7
```

```toml
[billing]
retention_years = 10
```

Before the account asks for its deletion, the account page (and the mini program) lists what
the deletion ends: the time paid and not used, without a refund; the offer prices it keeps;
codes it bought to give that nobody redeemed, which stay valid; its auto-renewals, which the
deletion cancels at their channels too; its prepaid credits, forfeited; usage of the month not
billed yet, which is not charged; and its orders, kept for the books. A bill of metered usage
that is to be paid stops the deletion until it is paid. The admin UI's deletion page lists the
same, the unpaid bills included, but does not stop at them. An account that pays for an
organization is not deleted at all, by anyone, until it hands the organization over or
dissolves it ([Organizations](#organizations)); a member just leaves its organization.

Backups made before keep what they held until they expire themselves, and the journal and the
reverse proxy keep their logs for as long as they are set to ("Logs").

### Two-step verification

Users turn two-step verification on themselves, on the account page: they scan a QR code with
an authenticator app (Google Authenticator, Microsoft Authenticator, 1Password, ...), enter a
code, and keep the ten recovery codes it shows once. From then on every web sign-in (the file
UI, the admin UI, the sign-in pages of Nextcloud apps and devices) asks for a code after the
password. App passwords do not change: devices and Nextcloud apps keep working. Remote access
for devices is available only on accounts that have it on, once `[connect]
require_two_factor` is true; during development it defaults to false ("Remote access").

- **The server's clock must be right** (NTP): codes change every 30 seconds.
- **The key file.** The TOTP secrets are encrypted with the key in `two_factor.key_file`,
  `/etc/gono-cloud/two-factor.key`, and the codes sent by mail are keyed with it ("Email"). The
  install script creates it at the path the configuration names (32 random bytes,
  `root:gono-cloud`, mode 0640) and never replaces it, nor a symbolic link put there;
  `config check` shows whether it exists. Keep it out of the data directory and the database's
  directory, which `serve` warns about. **Back it up with the configuration,
  apart from the database**: a copy of the database alone does not give the second factor
  away. Without the file, accounts with two-step verification cannot sign in, so `serve`
  refuses to start while any account uses it; restore the file, or reset those accounts with
  `gono-cloud user reset-two-factor`.
- **A lost phone.** The user signs in with a recovery code and turns two-step verification off
  and on again, or an admin resets it (the account's page in the admin UI, or
  `user reset-two-factor`). The account then signs in with its password alone until it turns it
  on again.
- **Turning it on ends the account's other browser sessions**, so that a session opened with
  the password alone does not outlive it.
- **Failures.** After 5 wrong codes in 15 minutes, or 20 in a day, the second step of the
  account is locked until the window passes. The account page shows its user when the password
  was right but the code was not, and when a recovery code was used.

## Quotas

Every account has one storage quota for everything it stores: the web file UI, WebDAV and the
Nextcloud apps, S3 objects, and unfinished uploads (the chunks of Nextcloud uploads and the
parts of S3 multipart uploads). Folders and empty files take no room. There are no quotas until
the configuration gives some:

```toml
[quota]
# What an account may store when no plan gives it more. Default: none (unlimited).
default = "10 GB"
# Days an account over its quota stays read-only before a cleanup may delete. Default: 365.
grace_days = 365

[products.my-drive.tiers.s200]
rank = 2
quota = "200 GB"   # while a plan of this tier runs
```

- **The quota of an account** is the largest `quota` of the tiers its plans run now, or
  `default` when that is larger or no plan gives one; without either it is unlimited. A quota
  an admin gives the account (its page in the admin UI, or `gono quota set alice "500 GB"`)
  wins over both, larger or smaller; `gono quota set alice none` takes it away. Sizes are
  written `"200 GB"` (powers of 1000) or `"50 GiB"` (powers of 1024).
  [templates/storage-plans](../templates/storage-plans/) sells storage this way.
- **Writes that do not fit are refused before their data is kept**: `507 Insufficient Storage`
  for WebDAV and the Nextcloud apps, `QuotaExceeded` with `403` for S3, and a message in the web
  file UI. A size announced up front (`Content-Length`, `OC-Total-Length`) is checked at once; a
  body is cut off as soon as it passes what is left. Replacing a file frees what it held, so a
  file can be updated close to the quota. Finishing an upload whose chunks or parts were counted
  already always succeeds. Uploads running at the same time are each checked against what is
  stored, so together they may pass the quota by what they carry.
- **Reading, downloading, moving and deleting always work.** An account over its quota (after a
  plan lapsed, a move to a smaller tier, or a smaller quota of its own) is read-only: it can
  store nothing, not even a folder, until it fits again.
- **What clients see.** WebDAV `PROPFIND` reports `quota-used-bytes` and
  `quota-available-bytes` (the lesser of what the quota leaves and the server's free space),
  the Nextcloud apps their quota, the web file UI and the account page what is stored of what
  quota, the account API and the mini program the same ([account-api.md](account-api.md),
  [wechat-miniprogram.md](wechat-miniprogram.md)).
- **Grace periods.** Every ten minutes the server looks at what accounts store. An account over
  its quota starts a grace period of `grace_days`; so does one that stores files while the file
  services a plan gave it lapsed, those an organization's seat gave it ended
  ([Organizations](#organizations)), or those its metered usage gave it while paid for
  ("Metered usage"), and no admin switched one on. It is told by mail (`[smtp]`)
  when the grace period starts, after 30 and 90 days, then every 30 days, and 30, 7 and 1 days
  before it ends; a notice missed while mail was off is not sent late, only the latest due one.
  The account page and the mini program show the grace period without mail. It ends when the
  account fits again, by a renewal, a larger plan, a seat given again, a top-up or deleting
  files.
- **Nothing is deleted on its own.** After a grace period ended, `gono quota cleanup` lists, for
  every such account, what is beyond its quota: its unfinished uploads, then its files, least
  recently modified first, until it fits (all of them when its file services lapsed). Only
  with `--yes` does it delete them, for good: there is no trash. It looks at each account
  again before it lists it and once more before it deletes, so an account that renewed, topped
  up or paid since the last review keeps what now fits; a file written after the list was made
  stays. Each account cleaned up is audited as `quota.cleaned` (files, uploads and bytes) and
  told by mail. Folders stay, emptied or not.
- **Taking files out.** While its file services are closed (a plan or a seat that lapsed, usage
  not paid for), an account cannot read its files through the server, during the grace period
  too: they stay stored until a cleanup deletes them. Laws on access to personal data, such as
  article 45 of China's Personal Information Protection Law, may require letting people take a
  copy of their data. Check what applies to you before you sell storage (the products of
  `templates/service-membership`, `templates/storage-plans` and `templates/metered-usage`); an
  admin can switch an account's file services on for it to download its files.

```sh
gono quota show                      # the accounts in a grace period, and when it ends
gono quota show alice                # what alice stores, her quota and where it comes from
gono quota set alice "1 TB"          # a quota of her own; `none` takes it away
gono quota cleanup --dry-run         # what a cleanup would delete
gono quota cleanup --account alice --yes
gono quota recount                   # rebuild what accounts store (see below)
```

The admin UI shows the same on each account's page, where its own quota is set, and lists the
accounts in a grace period under "Over quota" on the accounts page.

What an account stores is kept with its files' metadata, in the same transaction as every write
and delete, and `rescan` sets it from the disk. `gono quota recount` rebuilds it from the
metadata and re-reads the chunks of unfinished Nextcloud uploads; run it after restoring the
database from a backup. Both may run while the server runs.

## Metered usage

A server may sell usage by the meter: a product with meters prices up to four meters, which
every instance counts per account and writes to the database every minute:

| Meter | What it counts | For whom |
|---|---|---|
| `relay_bytes` | bytes relayed between devices at the full rate (the limited rate is free) | the devices' account |
| `download_bytes` | bytes of downloads over WebDAV, the web file UI and direct links, and of S3 `GetObject` | the account that downloads; for S3 the bucket's owner, anonymous downloads included |
| `storage_gb_days` | what the account stores ("Quotas"), sampled every hour, in GB-days | the account |
| `requests` | requests of WebDAV (direct links and the API of the Nextcloud apps included), of the web file UI and of S3 that were let in | the account; for S3 the bucket's owner, or the access key's account |

```toml
[products.my-cloud]
services = ["files", "webdav", "s3", "relay"]   # what funded usage grants, and what it meters

[products.my-cloud.meters.relay_bytes]
unit = "1 GB"            # what a price is for: a size, a number of requests like 10000, or for
                         # storage a size stored for days like "1 GB-day"
included = "20 GB"       # free each month while a plan of the product runs ("300 GB-days")
prices.CNY = "0.80"      # a unit in each currency of the product's sale

[products.my-cloud.plans.credits-50]
credits = true           # a top-up, priced in [products.my-cloud.sale.prices.CNY]

[billing]
due_days = 7             # how long an issued bill waits for its payment, 1 to 90
```

- **Several products.** Several products may have meters. Each meters the usage of the
  services it grants (`services`; the relay's traffic is the relay's): a request of WebDAV is
  metered by the product that grants WebDAV, a download of the web file UI by the one that
  grants the web files. Usage is charged once, so `config check` refuses two products with
  meters that grant the same service (direct connections, which are free, excepted), more than
  one product with `storage_gb_days` (an account's storage is one amount over the file
  services), and a meter that counts none of its product's services. Each product with meters
  is paid for on its own: an account has a billing account per product (currency, credits,
  postpaid terms, cap), a ledger and monthly bills per product, and credits bought as a plan of
  one product pay for that product's usage only. To split the file services from the relay, give
  one product `services = ["files", "webdav", "s3"]` and another `services = ["relay"]`.
- **Charging.** Every hour the server charges the hours that ended (two minutes after, so that
  every instance wrote its counts) at the meters' prices, in the currency of the account's billing
  account of the product. Fractions of a minor unit carry over to the next hour. Storage is
  sampled every hour and priced per size stored for a day (`unit = "1 GB-day"`): 24 hours of
  1 GB are one GB-day, and the bills and the usage page show GB-days. It is sampled only while
  the billing account that pays for it is not at its free tier: the hours an account (or its
  organization) has no billing account of the product, has spent its credits, reached its cap
  or has a bill overdue are not charged for storage. The allowance (`included`)
  holds each month, in the sale's `utc_offset`, for the hours a plan of the product ran; for
  storage it is in GB-days too (`"300 GB-days"`: 10 GB stored all month).
- **Who pays an hour.** An hour's usage is charged to whoever pays for the account's usage when
  the hour is charged, a few minutes after it ends, not when the usage happened: when a member
  joins or leaves a postpaid organization, the organization is dissolved or its postpaid terms
  change, up to about an hour of usage, and that hour's storage sample, may go to the
  organization's bill or to the member's own billing account rather than the other.
- **Billing accounts.** An account is charged for a product once it has a billing account of
  it, which a first top-up of the product or an admin (setting its currency) opens; until then
  its usage is counted and shown but not charged. Each billing account has one currency, which
  stays while it holds credits or owes a bill.
- **Services.** While its usage of a product is paid for (credits above zero, or postpaid within
  its cap and with no bill of the product overdue) an account may use the product's `services`
  without an admin switching them on. What counts is the billing account that pays for the
  account's usage now: its own, or its postpaid organization's
  ([Organizations](#organizations)). Every account with a billing account keeps the **free
  tier**: direct connections, with the relay at the limited rate, when the product's services
  include the relay or direct connections. The server reads the products' services when it
  starts.
- **Prepaid credits.** A paid order of a plan with `credits = true` adds its list price to the
  account's credits; such plans have no offer price, give no time, need no `tier` (even in a
  product with tiers) and never renew automatically.
  Usage spends the credits hour by hour, and the ledger on the account page lists every top-up,
  charge, adjustment and refund. When the credits fall below a fifth of the last top-up the
  account is told once (a mail and the `credits-low` event; with several products with meters,
  the mails about credits, bills and their automatic payment name the product in the subject
  and open with it). Once they are spent, the product's **metered services fall to
  their free tier**: the relay carries its devices at the limited rate, and the
  file services (web files, WebDAV, S3) are closed, with the grace period and notices of storage
  quotas for its files (reason "not paid for"). A top-up, or an admin's adjustment, lifts it at
  once. Services an admin switched on stay on. Refunding a top-up takes its credits back, even
  below zero.
- **Postpaid bills.** On an account's page in the admin UI, an admin lets it pay afterwards,
  with an optional cap a month. Its usage then goes on the bill of the month. When the month
  ends the bill is issued (a mail, `bill-issued`), due `due_days` later, with a reminder a day
  before. A bill not paid by its due date is overdue (a mail, `bill-overdue`) and the services
  its product meters fall to their free tier, until it is paid, for the accounts whose usage
  that billing account pays now: an account's own bill for itself while it pays for itself, an
  organization's bill for its members while it pays theirs. A member that pays for itself is
  not held back by its organization's overdue bill, nor by an old bill of its own while its
  organization pays. What its entitlements and other products grant (their services, licences,
  its files) and an admin's switches hold. A bill that automatic payment is charging turns
  overdue only once that charge failed. Usage beyond the cap is not billed, and the account is
  at its free tier for the rest of the month; the next month lifts it within a minute. A bill
  is paid as an order through the payment channels (`/account/billing`, the mini program); a
  full refund of that order reopens it.
  The account may also have its bills charged as they are issued ([Automatic payment of
  bills](#automatic-payment-of-bills)).
- **Deleting an account.** Its own deletion (the account page, the mini program) is refused
  while a bill is to be paid; an admin's goes ahead, and its deletion page lists the bill,
  which stays unpaid in the books. Its credits are forfeited.
- **Several instances** count on their own and write their counts under their name; the
  charges take the lease `metering`. Counts of an instance that stops are written on its way
  out.

The account page has a **Billing** tab (credits or postpaid terms, this month's usage and the
prices, the bills and the ledger), which switches between the products with meters
(`?product=<slug>`); the admin UI shows the same on the account's page, a panel per product
(with its own last 48 hours of usage), with forms for its currency, its credits (audited
`credits.adjusted`, with a note the account sees) and its postpaid terms;
`gono-cloud user billing NAME` lists an account's billing accounts across the products, and
`gono-cloud config check` lists the meters. Counters are kept for
400 days. [templates/metered-usage](../templates/metered-usage/) is a metered product to copy.

Storage meters count sizes stored for days: `unit` and `included` of `storage_gb_days` are such
sizes (`"1 GB-day"`, `"300 GB-days"`), and `config check` refuses a plain size there.

## Service management

```sh
sudo systemctl status gono-cloud
sudo systemctl restart gono-cloud       # after changing the configuration
sudo systemctl stop gono-cloud
sudo systemctl disable --now gono-cloud # stop it and do not start it at boot
```

On `stop` and `restart`, systemd sends SIGTERM. The server stops accepting connections, closes
notify_push WebSockets (clients reconnect on their own) and gives running requests, such as
uploads and downloads, up to 30 seconds to finish. systemd kills it after 45 seconds.

The unit runs the server with a strict sandbox: the whole file system is read-only for it except
`/var/lib/gono-cloud`, home directories are hidden, and it has no capabilities. Changes belong in
a drop-in, which upgrades keep:

```sh
sudo systemctl edit gono-cloud
```

```ini
[Service]
# A data directory or log file outside /var/lib/gono-cloud must be writable:
ReadWritePaths=/srv/gono-cloud/data
# A more detailed log filter (see "Logs"):
Environment=GONO_CLOUD_LOG=info,gono_server_dav=debug
```

### Changing the configuration

Edit `/etc/gono-cloud/config.toml` (`sudoedit` keeps the file's owner and mode), validate it,
then restart:

```sh
sudoedit /etc/gono-cloud/config.toml
sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml config check
sudo systemctl restart gono-cloud
```

`config check` prints the effective settings and warnings. Unknown keys are errors, so typos do
not go unnoticed.

### Several instances

When several instances of the server run against one MySQL database, each periodic job runs
on one of them at a time: the cleanup pass (`cleanup`), renewal reminders (`reminders`), the
grace periods of quotas (`quota`), the ends of entitlements (`entitlement-ends`), the delivery
of plugin events (`events`), the payment checks (`payments`), auto-renewal charges
(`mandates`), the service grants and ends of seats (`service-grants`), the charges of metered usage
(`metering`) and the mini program's messages (`wechat-messages`) each take a lease in the
database for their interval, and an instance that stops loses its leases when they run out
(within about ten minutes). The admin UI's
**Plugins** page shows which instance holds each job; an instance's name is random and new at
each start.

## Reverse proxy

Clients must reach the server only through a reverse proxy that terminates HTTPS. Set it up as
described in [reverse-proxy.md](reverse-proxy.md), which has tested configurations for nginx
and Caddy. Two settings of Gono Cloud have to match the proxy:

- `server.base_url` is the public origin, exactly as users open it. The server never derives it
  from request headers.
- `server.trusted_proxies` lists the proxies whose `X-Forwarded-For` headers are believed. The
  default configuration trusts `127.0.0.1` and `::1`, which fits a proxy on the same host.

The proxy is as trusted as Gono Cloud itself: HTTPS ends there, so it sees every password and
app password that clients send, and with remote access also every device's credential,
statement and address (`docs/connect-threat-model.md`, section 2). Keep it on a host and under
an administration you trust as much as the server; a hosting panel that manages it is part of
that.

## Email

With a mail server, users can add an email address to their account and reset a forgotten web
login password with a code mailed to it. Without one (the default) neither exists: the account
page says that the server cannot send mail, and the sign-in page has no "Forgot your
password?" link. Beside these codes the server mails only what concerns the account: renewal
reminders and auto-renewal notices, quota and grace-period notices, low credits, bills,
postponed deletions and the like, each where its section says. It sends no newsletters.

The codes are stored only as digests keyed with the key file of two-step verification,
`two_factor.key_file` ("Two-step verification" above; `serve` creates it when it is missing).
A code has only 6 digits, so an unkeyed digest could be reversed by trying them all; keyed, a
copy of the database or of a backup alone does not reveal a code that is still waiting, as
long as the key file is kept apart from it. Without the key file the email features are off as
without a mail server, and `serve` logs a warning saying so.

Put the password of the mail account into a file of its own, readable by the service, and turn
mail on in `/etc/gono-cloud/config.toml`; then restart the service:

```sh
sudo install -m 0640 -o root -g gono-cloud /dev/null /etc/gono-cloud/smtp-password
sudoedit /etc/gono-cloud/smtp-password    # the password on the first line
```

```toml
[smtp]
enabled = true
host = "smtp.example.com"
# The defaults: TLS from the first byte on port 465. For STARTTLS on port 587 instead:
# port = 587
# security = "starttls"
username = "cloud@example.com"
password_file = "/etc/gono-cloud/smtp-password"
from = "Gono Cloud <cloud@example.com>"
```

| Key | What it sets |
|---|---|
| `host`, `port` | The mail server that accepts the mail (submission). Default port: 465. |
| `security` | `tls` (the default): TLS from the first byte, usually port 465. `starttls`: plain SMTP upgraded with STARTTLS, usually port 587; a server that does not offer STARTTLS is refused before anything is sent. `none`: no encryption, accepted only for a mail server on this host (`127.0.0.1`, `::1` or `localhost`), such as a local Postfix that relays the mail. The server's certificate is checked against the CA list built into the binary (Mozilla's, through webpki-roots), not the system's store, so a certificate of a private CA is refused. |
| `username`, `password_file` | The account to sign in to the mail server with, and the file that holds its password (the first line; relative paths start in the directory of `config.toml`). Both or neither. The password never goes into `config.toml`; `config check` names the file and whether it exists, never the password, and `serve` reads it when it starts and refuses to start without it. |
| `from` | The sender of every mail, an address with an optional name. Many providers accept only the address of the account that signs in. |

`config check` validates the table and warns when the port does not fit `security` (465 with
`starttls`, 587 or 25 with `tls`), and when `files_ui` is off: the pages that send mail are part
of the web file UI. A mail that cannot be sent is logged as a warning; the codes and the texts
of the mails are never logged.

What users see:

- **Adding an address.** On the account page (Overview, "Email") a user enters the new address
  and the web login password (unless the browser confirmed it in the last 5 minutes), and a
  6-digit code goes to that address; entering it on the same
  page binds the address. A code is valid for 10 minutes and for 5 tries. Addresses are stored
  in lower case, and an address belongs to one account: that another account has it is said
  only when the code is entered, so only whoever receives the mail learns it, and the message
  does not say which account. Replacing or removing the address needs the password too, and the
  previous address gets a notice (which does not name the new one). A change ends the account's
  sign-ins waiting for their second step. The admin UI shows each account's address.
- **Forgot your password?** `/login/forgot` asks for the username or the email address. It
  always answers with the same page, "if this account has an email address, a code was sent to
  it", whether the account exists, has an address, is disabled or not, and as fast in every
  case, so that nothing can be learnt about accounts from it. The code goes to the account's
  address; with it and a new password, `/login/reset` sets the password. A reset ends every
  browser session of the account and its sign-ins waiting for their second step, is recorded in
  the audit log (`password.reset`) and is mailed to the address. App passwords stay valid, so
  devices and Nextcloud apps keep working. Disabled accounts cannot reset.
- **A reset code works only in the browser that asked for it.** `/login/forgot` sets a cookie
  (`gono_reset`, `__Host-gono_reset` on HTTPS; a random value of 256 bits, `HttpOnly`,
  `SameSite=Strict`, for 11 minutes) and binds the code to a keyed digest of it. Anyone who
  knows a username can have codes sent to the account's address, but cannot try the code the
  owner got (a try from another browser does not even count against it), and a request of
  theirs does not end the owner's code: a new code ends only the earlier one of the same
  browser. The reset page says when the browser has not asked for a code recently, and the
  mail says to enter the code in the browser window where it was asked for (a code read on a
  phone is typed into the computer that asked for it). A reset removes the cookie.
- **Two-step verification is not affected.** A reset changes the password only: an account
  with two-step verification is still asked for its code at the next sign-in. A lost phone still
  needs a recovery code or an admin ("Two-step verification" above).
- **Limits.** Adding addresses: one code a minute and ten a day per account. Resets: one code
  a minute and three a day per account and client network (the /24 of an IPv4 address, the /64
  of an IPv6 one, as `trusted_proxies` decides the client's address), and twenty a day per
  account in all, so an address gets at most twenty reset mails a day. A stranger on another
  network therefore cannot keep the owner from getting a code, short of asking from enough
  networks to use up the twenty; one on the owner's network (the same office or home router)
  shares that network's three. Requests for reset codes are also limited per client address,
  and wrong reset codes count as failed sign-ins of the client. Each code takes 5 tries, and a
  reset code only from its browser. Codes, with the digest of the browser and the network that
  asked, are removed a day after they were made. Mail is plain text in the language of the
  page (English or Chinese), and the only secret it carries is its code.

### Signing in with an email code

With mail working, the sign-in pages can also offer "Sign in with an email code": the user
enters an email address, a 6-digit code goes to it, and the code signs in to the account that
has the address. With `email_signup` an address no account has may create one with the code
instead. Both are off by default; they need `[smtp]` (`config check` refuses `email_code`
without it) and the web file UI:

```toml
[sign_in]
email_code = true
# Let an address that no account has create one (needs email_code):
email_signup = true
```

- **Where.** The sign-in page of the file UI and the sign-in page of a device or app that signs
  in (Login Flow, the consent page) link to `/login/code`; the admin UI's sign-in page does
  not. The code page goes on to the page it came from, so a device's sign-in continues with its
  consent page.
- **Nothing to enumerate.** Whoever enters an address gets the same page, "if this address can
  sign in here, a code was sent to it", and the server looks the address up only after
  answering. Without `email_signup` only an address that an enabled account has (or one waiting
  for its deletion) gets a code; with it so does an address no account has. The mail names no
  account.
- **Bound to the browser that asked**, like reset codes: a cookie (`gono_code`,
  `__Host-gono_code` on HTTPS; 256 random bits, `HttpOnly`, `SameSite=Strict`, 21 minutes) whose
  keyed digest the code's row holds. A stranger who enters someone's address has codes mailed to
  its owner, but can neither try them nor end the owner's. Wrong codes count as failed sign-ins
  of the client; a code takes 5 tries and is valid for 10 minutes.
- **What a right code does.** An enabled account with the address signs in; with two-step
  verification it still asks for its second step, as after the password. A sign-in by code
  confirms the browser session for 5 minutes, as a fresh sign-in with Google or WeChat does, so
  the account page's forms that need the password do not ask for it right after. An account
  waiting for its deletion gets the page that undoes it; a disabled one is told so. An address
  no account has leads to the sign-up form while `email_signup` is on (otherwise the page says
  that no account uses the address): a generated username (`em` and 8 letters or digits) to keep
  or change, a display name, and the terms of `terms_url` to accept, as for the other sign-ups.
  The account gets the address, no password and no service (`created_via = 'email'`, "Self-service:
  email code" in the admin UI), and may delete itself like other self-service accounts.
- **The last way in.** An account without a password and without a bound identity signs in
  only with its address: the account page refuses to remove it, and an identity of an account
  with an address may be unbound. (An address also lets a password be set by a reset.)
- **Limits.** One code a minute and five a day per address and client network, ten a day per
  address from every network (the most code mails an address gets), thirty a day per client
  network for every address, and 2000 a day for the server. Requests are also limited per
  client address. Sign-ups share the daily caps of the other sign-ups: five accounts a day per
  client network and 200 for the server.
- **Audit.** A sign-in by code records `signed_in` with `method: "email_code"` and a sign-up
  `account.created` with `via: "email"`, each with the client's address and never the email
  address. Log lines name the account, never the address.
- **Security.** Whoever controls the mailbox of an account's address can sign in with a code,
  short of two-step verification; the same control already resets the password. To keep an
  account out of this, remove its address or turn two-step verification on.

## WeChat

With `[wechat]`, the users of a WeChat mini program bind their WeChat to their account and then
sign in to the mini program with it. The server serves one mini program, the one whose AppID
and AppSecret it is given; a mini program session reads the account's name, services,
devices, products, orders and bills, changes its display name, buys, renews, redeems codes,
pays bills, joins organizations and sends store receipts, and, with a fresh sign-in of the
WeChat on the phone, signs out and revokes the account's devices and unbinds the WeChat. It
never reads files. Off by default: the account page then says that the server does not offer
a mini program, and the mini program's API answers `404`. The API, its errors and what the mini
program's developers set up are in [wechat-miniprogram.md](wechat-miniprogram.md).

What the mini program needs from WeChat, in its admin console (mp.weixin.qq.com):

- **A host name with an ICP filing (备案)** for the requests of the mini program (a "request合法域名")
  and for its QR links: WeChat accepts no other. It can be `base_url`'s host, or another host
  name that the reverse proxy forwards to Gono Cloud
  ([reverse-proxy.md](reverse-proxy.md#the-wechat-mini-program)). HTTPS with a valid
  certificate, as everywhere.
- **The rule "扫普通链接二维码打开小程序"** (scan ordinary QR codes to open the mini program),
  whose prefix becomes `qr_url_prefix`, for example `https://cloud.example.com/q/`. On
  `base_url`'s host use `/q/`: every path below it answers a page that tells a browser to scan
  the code with WeChat instead. The console asks for its verification file at the root of the
  prefix's host; `verify_file` serves it.

Put the AppSecret into a file of its own, readable by the service, keep the verification file
under the name WeChat gave it, and turn the mini program on in `/etc/gono-cloud/config.toml`;
then restart the service:

```sh
sudo install -m 0640 -o root -g gono-cloud /dev/null /etc/gono-cloud/wechat-secret
sudoedit /etc/gono-cloud/wechat-secret    # the AppSecret on the first line
sudo install -m 0644 ~/AbCdEf1234.txt /etc/gono-cloud/AbCdEf1234.txt
```

```toml
[wechat]
enabled = true
app_id = "wxd930ea5d5a258f4f"
secret_file = "/etc/gono-cloud/wechat-secret"
qr_url_prefix = "https://cloud.example.com/q/"
verify_file = "/etc/gono-cloud/AbCdEf1234.txt"
```

| Key | What it sets |
|---|---|
| `app_id` | The mini program's AppID, `wx` and 16 letters or digits, as its console shows it. Changing it later starts over: the bindings and sessions of the previous AppID no longer count, although the admin UI still lists those bindings on each account's page. |
| `secret_file` | The file that holds the AppSecret (the first line; relative paths start in the directory of `config.toml`). The AppSecret never goes into `config.toml`; `config check` names the file and whether it exists, never the secret, and `serve` reads it when it starts and refuses to start without it or with an empty one. It warns when others can read the file. |
| `qr_url_prefix` | The prefix of the QR links, exactly as the console's rule has it: an `https://` URL ending in `/`, without credentials, query or fragment, at most 200 bytes. Binding links are `<prefix>bind/<ticket>`. Its host may differ from `base_url`'s. |
| `allow_signup` | Optional, `false` by default. A WeChat bound to no account may create one in the mini program (`signup`): a generated username (`wx` and 8 letters and digits), no web login password and no service; the same limits and deletion as for Google and GitHub sign-ups ("Google and GitHub sign-in" below). |
| `web_sign_in` | Optional, `false` by default. The sign-in pages (`/login`, the Login Flow v2 page, `/manage/login`) offer "Scan with WeChat": a QR code that the mini program scans and confirms, after which the phone shows 6 digits that the user types into the browser. Turn it on once the mini program has its page that confirms web sign-ins ([wechat-miniprogram.md](wechat-miniprogram.md#signing-in-on-the-web-scan-confirm-deny-flow)). |
| `verify_file` | Optional. WeChat's verification file for the rule, served at `/<its file name>` with its exact content as `text/plain`, and nowhere else. Its name must be letters, digits, `-`, `_` and `.`, ending in `.txt`, as WeChat names it; it is read when `serve` starts (at most 4 KiB). Leave it unset to serve the file another way. |
| `message_state` | Optional, `formal` by default. The version of the mini program (`formal`, `trial`, `developer`) a subscription message opens; see "Subscription messages" below. |

**Phone apps.** The products' phone apps can grant their device registration with WeChat's own
login (OpenSDK `SendAuth`) instead of the browser ([connect-protocol.md](connect-protocol.md),
4.6). Each app needs, on WeChat's Open Platform (open.weixin.qq.com):

- the app registered there, with its Android package and signature, iOS bundle ID and Universal
  Link, or HarmonyOS bundle, and 微信登录 granted to it;
- **the mini program bound to the same Open Platform account.** WeChat then reports one unionid
  for a user in the mini program and in the apps, which is how the server finds the account of an
  app's login. A user whose WeChat was bound before that gets the unionid recorded at their next
  sign-in in the mini program; until then their app's login finds no account.

List each app with its own AppSecret, in a file of its own, and restart:

```toml
[[wechat.mobile_apps]]
app_id = "wx0123456789abcdef"
secret_file = "/etc/gono-cloud/wechat-app-secret"
```

The answer of `POST /gono/v1/login` then lists the AppIDs, and the apps offer 微信登录. The table
needs `[wechat]` enabled and remote connectivity (`[relay] enabled`); `config check` warns
otherwise, refuses an AppID that is the mini program's or listed twice, and names each secret file
and whether it exists. `serve` reads the secrets when it starts and warns when others can read
them. An app's WeChat login grants only what the consent page grants, with its checks: direct
connections on, two-step verification when `connect.require_two_factor` is on, and room for
another device. A WeChat bound to no account is told so, and nothing is granted.

**Subscription messages.** The server can tell the WeChat bound to an account that a device
was added to it (`device_added`), that devices were revoked (`device_revoked`), that an
administrator turned services on (`services_enabled`), and what its auto-renewals do
(`renewal_reminder`, `renewal_charged`, `renewal_failed`, `renewal_price`, `renewal_ended`,
`renewal_changed`;
[Auto-renewal](#auto-renewal)), as one-time subscription messages: the
mini program asks the user to accept them, and each acceptance lets the server send one
([wechat-miniprogram.md](wechat-miniprogram.md#subscription-messages-get-and-post-subscriptions)).
Choose a template for each message you want in the console (基础功能 → 订阅消息, from the public
library or applied for), and give its id and which of its keywords (`thing1`, `time2`, ...)
carries each value of the message:

```toml
[wechat.templates.device_added]
id = "Dv1aB2cD3eF4gH5jK6mN7pQ8rS9tU0vW1xY2zA3bC4d"
keywords = { device = "thing1", system = "thing2", time = "time3" }

[wechat.templates.device_revoked]
id = "Xh1eTpSl9a0BbLq3dZkTb2Lq4mVwP7vGRrYzQ1uM8s0"
keywords = { device = "thing1", by = "phrase2", time = "time3" }

[wechat.templates.services_enabled]
id = "Sv9zY8xW7vU6tS5rQ4pN3mK2jH1gF0eD9cB8aZ7yX6w"
keywords = { services = "thing1", time = "time2" }

[wechat.templates.renewal_charged]
id = "Rk3nTq8vW2yZ5aB7cD9eF1gH3jK5mN7pQ9rS1tU3vW5"
keywords = { product = "thing1", amount = "amount2", until = "time3", time = "time4" }
```

| Message | Values, and the keyword types that can carry them |
|---|---|
| `device_added` | `device`: the device's name (`thing`, `character_string`); `system`: its system, such as macOS (`thing`, `character_string`, `letter`); `time` (`time`, `date`). |
| `device_revoked` | `device`: the device's name, `<name> 等 3 台` for several revoked together (`thing`, `character_string`); `by`: 账户页, 小程序, 管理员 or 命令行 (`phrase`, `thing`); `time` (`time`, `date`). |
| `services_enabled` | `services`: the services turned on, such as 网页文件、WebDAV (`thing`); `time` (`time`, `date`). |
| `renewal_reminder` | `product`: the product's name (`thing`); `amount`: what is charged, such as ¥10.00 (`amount`, `thing`, `character_string`, which takes the digits alone); `channel`: the payment channel, such as 微信支付 (`thing`); `until`: the end of the time paid (`time`, `date`); `time` (`time`, `date`). |
| `renewal_charged` | `product`, `amount` and `time` as above; `until`: the new end of the time paid. |
| `renewal_failed` | `product`, `amount` and `time` as above; `reason`: the channel's words, such as 余额不足 (`thing`). |
| `renewal_price` | `product` and `time` as above; `price` and `new_price`: the price consented to and the higher one (the types of `amount`); `until`: when auto-renewal ends without consent. |
| `renewal_ended` | `product` and `time` as above; `reason`: why, such as 多次扣款失败 (`thing`); `until`: the end of the time paid. |
| `renewal_changed` | `product`, `amount` and `time` as above; `plan`: the name of the plan it renews now, such as 专业版（月付） (`thing`); `amount`: its price per period; `until`: when it is charged next. |

- Every keyword of the template needs a value, or WeChat refuses the message; a value without a
  keyword is left out. `config check` refuses unknown values, keywords of a type that cannot
  carry their value, and a keyword named twice. Times are China Standard Time (UTC+8); values are
  cut to what their keyword type takes.
- `message_state` in `[wechat]` (`formal` by default, `trial` or `developer`) is the version of
  the mini program a message opens when tapped; the page must exist there.
- The changes queue the messages themselves, in the CLI too (`gono-cloud user services`,
  `device revoke`); the server sends them every few seconds and drops what it could not send
  within an hour. Sending needs the mini program's access token from `api.weixin.qq.com`: when
  the console has an IP whitelist (开发管理 → 开发设置), add the server's outgoing address, or the
  log says WeChat refuses it (`40164`). The log names the message and never the openid.
- Replacing a template's id makes the sends users accepted for the old one count nothing; the
  mini program asks them again. A message without a template is not sent and not offered.

`config check` validates the table and warns when `files_ui` is off (the panel that binds is on
the account page, part of the web file UI) and when `qr_url_prefix` is on `base_url`'s host but
outside `/q/` (a browser that opens a link would get `404`). The server connects to
`https://api.weixin.qq.com` (port 443) to exchange the mini program's sign-in codes (and, with
templates, to send subscription messages), through
rustls with the CA list built into the binary, so outgoing HTTPS to that host must be allowed.
It never logs the AppSecret, sign-in codes, tickets, session tokens or openids.

What users see:

- **Binding.** On the account page (Overview, "Ways to sign in", WeChat's "Bind") a user confirms
  with the web login password (unless the browser confirmed it in the last 5 minutes), and the page
  shows a QR code with the time it expires. Scanned with WeChat on the phone, it opens the mini
  program, which binds the user's WeChat to the account. A QR code is valid for 10 minutes and once,
  a new one ends the previous one, and it binds only when the mini program reports that it was
  opened by scanning it on a phone, or that its own scanner read it with the camera, not on a
  desktop and not from an image, the album or a chat (a safeguard against forwarded codes; the mini
  program reports this itself). Before it binds, the mini program can name the account the code is
  for, so that a user who was sent someone else's code sees it. Whoever scans the code gets the
  account in the mini program, so the page says not to share it. An account has one WeChat of the
  mini program at most, and a WeChat belongs to one account.
- **Signing in again.** Once bound, the WeChat signs in to the mini program however it was
  opened, on a phone: from the chat list, after logging out, on a new phone. Only binding needs
  the scan. WeChat on a desktop or in the developer tools signs in to nothing.
- **Devices in the mini program.** The mini program lists the account's devices as the account
  page does, stops remote access for one, and revokes one (after a second confirmation, with the
  devices it introduced that the user ticks). Every such action takes a fresh sign-in of the
  account's WeChat on the phone, in place of the account page's second step, and works whether
  or not the account has direct connections. The audit log names the actor `mini_program`.
- **Unbinding** ("Unbind" in the same panel) asks to confirm it is you the same way, and signs
  the mini program out on every phone. The mini program unbinds too, with a fresh sign-in of the
  WeChat on the phone, unless WeChat is the account's last way in (no web login password, no
  email address and no other identity). Disabling or deleting an account ends its mini program
  sessions as well; otherwise a session ends 30 days after its last use.
- Neither changes the web login: browser sessions, app passwords and two-step verification stay.
  The audit log records `identity.bound` (`how: "mini_program"`) and `identity.unbound` (`how`:
  `account_page`, `mini_program`, `admin` or `cli`) with the AppID, never the openid. The admin UI
  lists each account's identities with when they were bound and last used, and unbinds them; so do
  `gono-cloud user identities` and `user unlink`.
- **Signing in on the web** (`web_sign_in`). The sign-in page shows a QR code for this browser,
  valid for 2 minutes and renewed while the page is open; it reloads every 3 seconds without
  JavaScript. Scanned and confirmed in the mini program, the phone shows 6 digits, valid for 2
  minutes and 3 tries, which the user types into the browser: a QR code forwarded from someone
  else's browser signs in nothing. It signs in without two-step verification, like every
  third-party sign-in; the admin UI admits admin accounts only. The account page confirms it is
  you the same way. Wrong digits count against the browser's address like failed sign-ins.
- **Messages** (`[wechat.templates]`). A user who accepted them in the mini program gets a WeChat
  message when a device is added to the account, when devices are revoked (by whom), when an
  administrator turns services on, and before, after and instead of an auto-renewal charge;
  tapping one opens the mini program on the device, the account or the product.
- **Limits.** `session`, `bind`, `bind/preview`, `scan`, `confirm` and `deny` of the mini
  program are limited per client address like the sign-in pages: failures count, successful
  calls do not. Each account may act on its devices 10 times a minute from the mini program.

## Google and GitHub sign-in

With `[oauth.google]` and `[oauth.github]`, users sign in with their Google or GitHub account
next to the web login password: on `/login`, on the page of Login Flow v2 (Nextcloud clients and
device registration), and on `/manage/login`. On the account page ("Ways to sign in") they bind
and unbind them. Both are off by default; without them the sign-in pages are as before.

Register the server with the provider first:

- **Google:** in the Google Cloud console, an OAuth client of type "Web application" with the
  authorized redirect URI `https://cloud.example.com/login/oauth/google/callback`. The server
  asks for the scopes `openid email profile`: the identity (`sub`), the address and the name.
- **GitHub:** an OAuth app (Settings, Developer settings, OAuth Apps) with the authorization
  callback URL `https://cloud.example.com/login/oauth/github/callback`. The server asks for the
  scope `user:email`: the account's numeric id, login and name need none, its verified addresses
  do. It uses PKCE, which GitHub accepts.

`config check` prints the redirect URIs to register. Put each client secret into a file of its
own, readable by the service, and turn the provider on; then restart the service:

```sh
sudo install -m 0640 -o root -g gono-cloud /dev/null /etc/gono-cloud/google-secret
sudoedit /etc/gono-cloud/google-secret    # the client secret on the first line
```

```toml
[oauth.google]
enabled = true
client_id = "1234567890-abc.apps.googleusercontent.com"
client_secret_file = "/etc/gono-cloud/google-secret"

[oauth.github]
enabled = true
client_id = "Ov23liAbCdEf"
client_secret_file = "/etc/gono-cloud/github-secret"
```

| Key | What it sets |
|---|---|
| `client_id` | The client ID of the provider's console. Changing it later keeps the bindings: Google's `sub` and GitHub's user id do not depend on the app. |
| `client_secret_file` | The file that holds the client secret (the first line; relative paths start in the directory of `config.toml`). The secret never goes into `config.toml`; `config check` names the file and whether it exists, never the secret, and `serve` reads it when it starts and refuses to start without it. It warns when others can read the file. |

`config check` warns when `base_url` is not HTTPS (the providers send the browser back to it,
and refuse plain `http` redirect URIs except for `localhost`) and when `files_ui` is off (the
sign-in pages belong to the web file UI). The server connects to `https://accounts.google.com`
and `https://oauth2.googleapis.com` for Google, and to `https://github.com` and
`https://api.github.com` for GitHub (port 443), through rustls with the CA list built into the
binary. It reads the user's identity, address and name, revokes the access token at once and
keeps no token. Codes, states, tokens, the providers' ids of users and their addresses are never
logged; log lines name the account.

What users see:

- **A bound identity signs in**, and two-step verification is not asked: the provider's own
  second step stands in for it. A third-party sign-in of a disabled account is refused.
- **Automatic binding.** A Google or GitHub account whose address the provider verified, and
  which equals the address an account here proved with a code ("Email" above), is bound to that
  account at its first sign-in and signs in. The address gets a notice, and the audit log records
  `identity.bound` with `how: "email"`. Only addresses the account verified itself count, and an
  account with an identity of the provider gets no second one.
- **Any other identity** leads to a page that offers to sign in with the username and password,
  after which the user confirms binding it ("Bind the Google account a@gmail.com to alice?").
  That password sign-in asks for the second step as usual.
- **On the account page,** binding sends the user to the provider after confirming it is them;
  the identity must not belong to another account. Confirming it is you also works with a fresh
  sign-in of a bound Google or GitHub account, and an account without a web login password sets
  one there after such a sign-in.
- **The admin UI** takes the same sign-ins; only admin accounts get a session.
- **Sign-up** (`allow_signup = true` in a provider's table, off by default). An identity bound to
  no account may then create one ("Create an account"): a generated username (`gg` or `gh` and 8
  random letters and digits, changeable on the account page until a device or app signs in, once a
  day), the provider's name as the display name, no web login password and no service, like every
  account. A network signs up 5 accounts a day at most, the server 200. With `[sign_in]
  terms_url`, the page links the terms and asks to accept them. The new account goes on to the
  page its sign-in started from (a device's consent page, for one), or else to the account page.
  The admin UI marks such accounts ("Self-service: Google") and lists them under "Self-service";
  administrators get no notice. Such an account deletes itself on the account page, with or
  without a password ("Deleted accounts"): it is disabled at once, a sign-in within 7 days undoes
  it, and then the server deletes it with its files and devices as an administrator would. The
  admin UI shows the pending deletion and undoes it or deletes at once.

```toml
[oauth.google]
allow_signup = true

[sign_in]
terms_url = "https://cloud.example.com/terms.html"
```

Security notes:

- **Whoever controls an account's mailbox can sign in to it**, through a Google or GitHub account
  with that address, without its two-step verification. This was decided; what is left against
  it is the notice mail, the `identity.bound` record with `how: "email"`, and that only addresses
  the account verified itself count. Through the admin UI, control of an admin's mailbox
  therefore gives the admin UI: to keep an admin account out of this, remove its email address.
- **Login CSRF and replay.** The `state` of a sign-in is random, used once, valid for 10 minutes
  and bound to a cookie of the browser that started it (`__Host-gono_oauth`, `SameSite=Lax`);
  PKCE ties the code to the server, and Google's `nonce` ties its ID token to the state. A
  callback in another browser does nothing. The redirect URI is fixed, and where the user goes
  afterwards stays on the server. Failed callbacks count against the client address like failed
  sign-ins.
- **Reachability.** Google is not reachable from mainland China, neither from a server there nor
  from users' browsers, and GitHub often is slow from there: a server in mainland China offers
  WeChat only. A provider that cannot be reached shows "not possible right now"; the password
  works as before.

## The S3 API

S3 clients and applications can upload files to Gono Cloud and publish them for anonymous
download ([s3.md](s3.md) describes it for users). It is off by default (`[s3]`,
`enabled = false`). What it needs:

| | |
|---|---|
| **A host name of its own** | For example `s3.example.com`, with DNS pointing at this host and a certificate. It must not be `base_url`'s host name. |
| **A server block in the reverse proxy** | HTTPS for the host name, forwarded to `s3.bind` (`127.0.0.1:16104`) with `Host` unchanged: [reverse-proxy.md](reverse-proxy.md#the-s3-api). |
| **The key file** | The secrets of access keys are encrypted with `two_factor.key_file`, like TOTP secrets. `serve` refuses to start the S3 API without it. |
| **Virtual-hosted style** (optional) | `<bucket>.s3.example.com` besides `s3.example.com/<bucket>`: `s3.virtual_host_domain`, a wildcard DNS record `*.s3.example.com` and a wildcard certificate ([reverse-proxy.md](reverse-proxy.md#virtual-hosted-style)). Path style works without it. |
| **Websites** (optional) | Buckets with a website configuration as static sites at `<bucket>.web.example.com`: `s3.website_domain`, a domain of its own with a wildcard DNS record and certificate, forwarded to `s3.bind` like the S3 host ([reverse-proxy.md](reverse-proxy.md#websites)). |

Turn it on in `/etc/gono-cloud/config.toml` and restart the service:

```toml
[s3]
enabled = true
public_url = "https://s3.example.com"
# Let bucket owners publish files for anonymous download. Off by default.
# allow_anonymous = true
# Buckets as host names too (<bucket>.s3.example.com); needs wildcard DNS and a certificate.
# virtual_host_domain = "s3.example.com"
# Buckets as static websites (<bucket>.web.example.com); a wildcard of its own.
# website_domain = "web.example.com"
```

Then create a bucket and an access key, for example for the admin account (users can do the
same on their account page):

```sh
sudo -u gono-cloud gono-cloud s3 bucket create admin photos
sudo -u gono-cloud gono-cloud s3 key create admin --label "photo app"
# Publish objects uploaded with the public-read ACL (needs allow_anonymous):
sudo -u gono-cloud gono-cloud s3 bucket set admin photos --anonymous acl
```

`s3 key create` prints the access key id and the secret key once. Without `--bucket` the key
reaches every bucket of the account; `--bucket photos:view` limits it to reading one bucket.
`s3 key list`, `s3 key delete`, `s3 bucket list`, `s3 bucket bind` (an existing folder) and
`s3 bucket unbind` manage the rest.

## The relay

Devices of remote products ([Products](#products)) connect to each other directly when they
can. When they cannot, for example behind two NATs, they send their packets through a relay.
The packets are encrypted end to end between the devices; the relay forwards them without
seeing their content. The relay also tells devices the public address it sees them at (QUIC address
discovery, QAD), which they need to punch through NAT and connect directly. Gono Cloud can run
this relay; it is off by default (`[relay]`, `enabled = false`).

What it needs:

| | |
|---|---|
| **A host name of its own** | For example `relay.example.com`, with DNS pointing at this host and a certificate. The relay cannot run below a path, so it cannot share `base_url`'s host name. |
| **A server block in the reverse proxy** | HTTPS for the host name and WebSockets forwarded to `relay.bind` (`127.0.0.1:16103`); on port 80, `/generate_204` and the ACME challenges of the certificate: [reverse-proxy.md](reverse-proxy.md#the-relay). Gono's devices do not need port 80. |
| **UDP 7842 open** (for QAD) | Devices reach QAD directly, not through the proxy. |
| **A copy of the certificate** (for QAD) | QUIC brings its own TLS, so the relay needs the certificate of its host name and the key, readable by the service user. |
| **An https `base_url`** | Devices register and keep their control channel on the main host name (`/gono/v1/`), with their credentials; without HTTPS, remote access is off and the relay admits only `relay.allowed_endpoints`. |

### Turning it on

A fresh install with `--relay-host relay.example.com` writes `[relay]` with `enabled = true` and
`public_url`, creates `/etc/gono-cloud/relay-tls/` for the certificate, and lists the remaining
steps. On an existing installation, edit the configuration:

```toml
[relay]
enabled = true
public_url = "https://relay.example.com"

# QUIC address discovery, once the certificate is in place (below).
qad_bind = "[::]:7842"
tls_cert = "relay-tls/fullchain.pem"   # relative to the configuration file
tls_key = "relay-tls/privkey.pem"

# Optional: devices that may use the relay without being registered (tests, a relay on a host
# of its own): the 64 hex digits a product shows for a device.
# allowed_endpoints = [
#   "6f6e8a2a5c1d0b9e7f3a4c2d1e0f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f",  # laptop
# ]
```

Then validate the configuration and restart the service (see "Changing the configuration").
`config check` warns while QAD is off. `serve` admits the devices registered for remote access
("Remote access" below), and the devices of `relay.allowed_endpoints` besides. A device that is
refused is named in the log, with its full id:

```text
INFO gono_server_relay::access: relay connection refused: the device is neither registered for remote access nor in relay.allowed_endpoints device=6f6e8a…
```

Optional: `relay.max_client_bytes_per_sec` and `relay.max_client_burst_bytes` limit what the
relay reads from one device connection.

### The certificate for QUIC address discovery

The reverse proxy owns the certificate of the relay's host name, and the service user cannot
read it (certbot keeps private keys readable by root only). Copy the certificate and the key
into `/etc/gono-cloud/relay-tls/` after every renewal; the relay reads them again every
`relay.tls_reload_interval_secs` (an hour by default), so a renewal needs no restart. It takes a
renewal up only once the key belongs to the certificate: a read that falls between the copies
of the two files keeps the previous pair in service and logs `relay certificate not reloaded`,
and the next read picks the renewal up. The relay does not start while `qad_bind` is set and the
files are missing or do not belong together.

With **certbot**, a deploy hook does it after each renewal. The certificate itself comes from
certbot's nginx plugin (`certbot --nginx -d relay.example.com`) or from
`certbot certonly --webroot -w /var/www/letsencrypt -d relay.example.com`, whose challenges the
relay's server block in [reverse-proxy.md](reverse-proxy.md#the-relay) serves on port 80. Save
the hook as `/etc/letsencrypt/renewal-hooks/deploy/gono-cloud-relay` and make it executable:

```sh
#!/bin/sh
# Hands the renewed certificate of the relay's host name to Gono Cloud.
set -eu
case ${RENEWED_LINEAGE:-} in
*/relay.example.com) ;;
*) exit 0 ;;
esac
install -m 0644 -o root -g gono-cloud "$RENEWED_LINEAGE/fullchain.pem" /etc/gono-cloud/relay-tls/fullchain.pem
install -m 0640 -o root -g gono-cloud "$RENEWED_LINEAGE/privkey.pem" /etc/gono-cloud/relay-tls/privkey.pem
```

Run it once by hand for the certificate certbot already has:

```sh
sudo chmod 0755 /etc/letsencrypt/renewal-hooks/deploy/gono-cloud-relay
sudo RENEWED_LINEAGE=/etc/letsencrypt/live/relay.example.com \
  /etc/letsencrypt/renewal-hooks/deploy/gono-cloud-relay
```

With **Caddy**, which renews on its own schedule, copy the files daily instead, for example from
`/etc/cron.daily/gono-cloud-relay` with the same two `install` lines. Caddy keeps them under its
data directory (`caddy environ` shows it), in
`certificates/acme-v02.api.letsencrypt.org-directory/relay.example.com/relay.example.com.crt`
and `.key`.

### Hosts in mainland China

Cloud providers in mainland China (Tencent Cloud, Alibaba Cloud and others) intercept plain
HTTP on port 80 for domains without an ICP filing (备案): clients get a redirect to the
provider's block page, although the server's access log shows the request answered as usual.
For the relay's host name, and for `base_url`'s, this means:

- **Certificates need DNS validation (DNS-01).** HTTP-01 fails: the CA reads the block page
  instead of the challenge, and reports an error such as `reader size limit exceeded`. This
  applies to every client that validates over port 80: certbot's webroot and nginx plugins,
  Caddy's HTTP challenge, and the file validation of hosting panels. Use certbot with a DNS
  plugin, acme.sh with the DNS API of your DNS provider, Caddy with a DNS provider module, or
  the DNS validation of the panel. Renewals use the same validation as the first issue, so
  switch before the certificate is due.
- **Probes on port 80 are unavailable.** `/generate_204` over plain HTTP returns the block
  page. Gono's devices do not use it (they skip iroh's captive-portal check), so remote
  access works without it; other iroh clients would take the block page for a captive
  portal, which only makes them probe again more often.
- **HTTPS on port 443 and UDP 7842 were not intercepted** when this was written: the relay's
  WebSocket, its HTTPS probe, QUIC address discovery and the control channel work. Providers
  may extend the block; an ICP filing, or a host outside mainland China, avoids it.

### Checking it

- The log shows `relay listening` with the public URL, the address and, when QAD is on, its
  socket.
- The admin UI's overview shows the relay's host name, the allowed devices connected now, the
  traffic it relayed and the connections it refused, or "no address discovery" while QAD is
  off.
- The admin UI's **Relay** page (`/manage/relay`) shows more:
  - its settings: who may connect, address discovery, the certificate and the rate limit;
  - its counters;
  - the devices connected right now, with their accounts and whether their control channel
    is open;
  - the last sessions devices reported, with the path they took (direct or relayed);
  - the revoked devices that tried to connect.
- [reverse-proxy.md](reverse-proxy.md#checking-the-relay) has `curl` checks for the proxy.

### Remote access

With the relay enabled and an https `base_url`, Gono Cloud serves remote access under
`/gono/v1/` on the main host name; `gono-cloud serve` logs `remote connectivity enabled`. The
protocol is [connect-protocol.md](connect-protocol.md), and
[connect-threat-model.md](connect-threat-model.md) says what it protects against.

- **Registering a device.** A device of a remote product signs in through the browser like a
  Nextcloud client: it opens a link, the user signs in with the web login password, and the
  consent page names the device, its platform and its short device ID, which the device shows as
  well. The device gets a credential of its own, without access to files.
- **Two-step verification is required** when `[connect] require_two_factor = true`. Then only
  accounts with two-step verification on ("Two-step verification" above) register devices,
  reach each other's addresses and use the relay, and the consent page of a device leads
  through turning it on and comes back.
- **For now it is not required by default.** While remote control is in development,
  `require_two_factor` defaults to false, so that test accounts need no authenticator: every
  enabled account registers devices and uses the relay, and two-step verification stays
  voluntary (users who turn it on still enter codes at every web sign-in). `config check`, the
  log of `serve` and the admin UI warn about it. This is a temporary setting: the default
  becomes true before remote control is released. To require it now:

  ```toml
  [connect]
  require_two_factor = true
  ```
- **The account page** lists the account's devices on its "Direct connections" tab
  (`/account/direct`), whether they are online, and lets a device ask the account's other
  devices to pair for an hour. Its "Relay" tab (`/account/relay`) shows the account's devices
  connected to the relay and the sessions they reported. Both need the account's direct
  connection service.
- **Stopping remote access** for a device that stays in use: "Stop remote access" on the
  account page signs it out. It keeps its key and its pairings, and can sign in again.
- **Revoking a device** (lost, stolen, retired) is final for its key: the account's other
  devices forget it, on the local network as well, and it can never be registered again on
  this server. Revoke on the account page or the admin UI, both of which ask for confirmation
  on a page of its own, or with the CLI:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml device list alice
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml device revoke alice <ENDPOINT_ID>
  ```

  The CLI asks for the device's short ID, or takes `--confirm <ENDPOINT_ID>` without a terminal.
  A running server picks the revocation up within seconds: it closes the device's control
  channel and disconnects it from the relay.
- **The audit log** records registrations, revocations, connection requests, pairings and the
  sessions devices report, never what they send each other, for 180 days, also after the
  account is deleted ("Deleted accounts").
- **The reverse proxy** forwards the WebSocket upgrade of `/gono/v1/ws`, as for `/push/ws`
  ([reverse-proxy.md](reverse-proxy.md#nginx)).

### A relay on a host of its own

`gono-cloud relay` runs only the relay, without the file server: no database and no data
directory. It cannot read the device directory, so it admits only the devices of
`relay.allowed_endpoints`. It reads the same configuration file, which still needs the required
keys of `[server]`, `[storage]` and `[db]`, and `relay.enabled = true`. Run it with a copy of the
systemd unit whose `ExecStart` is `/usr/local/bin/gono-cloud relay`, and do not run `serve` with
the same `[relay]` on that host.

## Products

The products whose devices sign in to the server are named in the configuration, one
`[products.<slug>]` table each; the slug is what the product's devices send (`a-z`, `0-9` and
`-`, at most 32 characters):

```toml
[products.example-app]
name = "Example App"
name_zh = "示例应用"                 # optional: the name on Chinese pages
site_name = "Example App"           # optional: the masthead and tab titles of its pages
class = "licence-only"              # or "remote", the default
seats = 5                           # devices that may hold a licence at once (1 to 50)

[products.example-app.tiers.basic]
rank = 1

[products.example-app.tiers.pro]
rank = 2
seats = 10
features = ["rich-clipboard"]

[products.example-app.plans.basic-month]
tier = "basic"
months = 1

[products.example-app.plans.pro-year]
tier = "pro"
months = 12
name = "Pro, yearly"
name_zh = "专业版按年"

[products.example-remote]
name = "Example Remote"
```

- **Classes.** A `remote` product's devices use remote access ([The relay](#the-relay)); a
  `licence-only` product's devices sign in to hold a licence only ([Licences](#licences)). A
  slug the configuration does not name is remote. So that taking a product out of the
  configuration cannot turn its devices into remote ones, `serve` refuses to start while the
  database holds licences, entitlements, codes or orders (of accounts that exist) of a product
  it does not declare, and names them: declare such a product again, on sale or not. It checks
  before it migrates the database, and so do the commands that would migrate it; `gono-cloud
  config check --database` runs the check alone.
- **Tiers** are what an entitlement unlocks: seats (the product's when unset) and features,
  which licence tokens carry for the product to check. A higher `rank` is an upgrade. A product
  without tiers has one, `default`. `quota` is the storage quota the tier gives while it runs
  ([Quotas](#quotas)); `services` are the services of this server it opens while it runs, and
  the product's `services` those every tier opens ([Service grants](#service-grants)).
- **Plans** are what a grant adds: `months` (calendar months) or `days` of a tier. Their IDs
  (`a-z`, `0-9` and `-`, at most 32 characters) are what the admin UI, the CLI, activation codes
  and orders name; their names are made from their length ("Monthly", "7 days") unless `name`
  and `name_zh` say otherwise. A licence-only product without plans can be granted nothing, and
  `config check` warns of it.
- **Perpetual plans.** `kind = "perpetual"` with `updates_months` (1 to 120) instead of `months`
  or `days` sells a tier for good, with that many months of updates ("Perpetual licences" in
  [Licences](#licences)). A perpetual plan is no trial, and no trial converts to one.
- **Free trials.** `trial = true` makes a plan a free trial: each account may start it once
  per product, from the purchase page or the mini program, while the product is on sale; it
  has no price. Of a product with `organizations = true`, each organization may start it once
  too (its payer, on the Organization tab); organizations' holders try no other product. A trial with `trial_mandate = true` (and `converts_to`, the plan it turns into)
  needs a signed auto-renewal of that plan ("Auto-renewal" under "Payments"): it is offered
  where a channel of the sale signs mandates, and `config check` warns about one without
  `converts_to`.
- **Credits and meters.** `credits = true` makes a plan a top-up of prepaid credits instead of
  time, and `[products.<slug>.meters.<meter>]` prices metered usage of the product's services;
  several products may have meters, each for services of its own ([Metered
  usage](#metered-usage)).
- **Plugins.** `plugin` names the product's plugin, a component file whose SHA-256
  `plugin_sha256` gives; `allow_grant` lets it grant its own product, `http_hosts` are the
  hosts it may reach, `keys` its key files by name and `settings` a table it reads
  ([plugins.md](plugins.md)). The plugin decides who may buy, changes grants, adds fields to
  licence tokens, takes codes of its own, hears the product's events and serves pages below
  `/products/<slug>/x/` and endpoints below `/gono/v1/products/<slug>/x/`. `serve` refuses to
  start when it does not load; `gono-cloud plugin reload` loads a changed one without a
  restart. `templates/subscription-licence` in the repository is a product to start from: a
  plugin, a configuration and pages.
- `gono-cloud config check` lists each product with its class, tiers and plans.

### Service grants

A product can sell the services of this server (`files`, `webdav`, `s3`, `direct`, `relay`, as
in [Managing accounts](#managing-accounts)): its `services`, and those of the tier whose time
runs, are open for the account while that time runs, beside the admin's switches.
`templates/service-membership` in the repository is a membership to start from.

```toml
[products.example-plus]
name = "Example Plus"
class = "licence-only"
services = ["files", "webdav"]      # every tier opens these

[products.example-plus.tiers.plus]
rank = 2
services = ["s3", "relay"]          # this tier adds these
```

- **Every check** reads the same: the web file UI, WebDAV and the Nextcloud apps (their app
  passwords included), S3 access keys and public buckets, device registration, direct
  connections, the relay, the account page and the mini program. A grant never turns an
  admin's switch on, and an admin's switch keeps its service open after a lapse.
- **On the time line.** A higher tier's time runs first, so an upgrade adds its services at once
  and they fall back to the lower tier's when it ends. A trial grants what its tier grants.
- **Lapses** close the services within 30 seconds (one instance at a time runs the job, under
  the lease `service-grants`; open relay connections follow within another 30). The server
  also rewrites every grant when it starts, so a tier that gained or lost a service counts from
  then on. A lapse of the file services starts the account's grace period like a lapse of a
  storage plan ([Quotas](#quotas)): its files stay, closed to reads and downloads, until the
  services open again or a cleanup after `grace_days`.
- **Where it shows.** The account page marks each service an entitlement grants with the
  product and the end of its time ("Through Example Plus until …"), the products tab and the
  admin UI list the services of each entitlement, `gono-cloud user services NAME` prints what
  grants each service, the account API's entitlements carry `services`
  ([account-api.md](account-api.md) 5.1), and the mini program's `GET account` has `granted`
  ([wechat-miniprogram.md](wechat-miniprogram.md)).

### Organizations

A team buys a product once and hands its seats to its people. An organization has a name, one
payer (an account) and members, accounts that accepted an invitation; the payer is a member
too, and an account belongs to one organization at most. Members share no files and have no
roles beyond the payer: each keeps its own files, devices, quotas and entitlements.
`templates/team-seats` in the repository is a team product to copy.

```toml
[products.example-team]
name = "Example Team"
class = "licence-only"
organizations = true      # organizations may buy it. Default: false
member_devices = 3        # devices of each member with a seat that hold a licence, 1 to 50. Default: 5
seats = 5                 # on an organization's entitlement: seats for members

[products.example-team.sale.seat_prices.CNY]
default = "30"            # an add-on seat a month, prorated to the end of the period
```

- **Creating one.** An admin creates an organization and names its payer, on the admin UI's
  **Organizations** page or with `gono-cloud org create "Acme" --payer alice`. Each one gets
  a **holder**: an account of its own (`org-<id>-<random>`) that holds what the organization
  buys, its orders, its billing account and its bills. Nobody signs in as it: it is disabled,
  cannot be enabled, has no password and is left out of the lists of accounts; its page in the
  admin UI shows its entitlements, orders and bills like any account's, and mails about it go
  to the payer.
- **Members.** The payer invites on the account page's **Organization** tab (or in the mini
  program): each invitation is a 12-character code and a link that carries it, for one person,
  valid 7 days; at most 100 wait at once. An account joins with the code, from the link or
  typed on the tab. A member may leave; the payer may remove a member; the payer may hand the
  organization to another member, and an admin may make any account its payer (it joins).
- **Buying.** The payer buys for the organization from the Organization tab: plans,
  upgrades and add-on seats of the products with `organizations = true`, through the payment
  channels as for itself, with auto-renewal where a channel signs mandates ([Auto-renewal](#auto-renewal))
  and a trial plan (`trial = true`) once per organization and product. Credits and codes to
  give are not sold to organizations. The payer sees and pays the organization's orders and
  bills on the Organization tab. An admin may also grant the holder a plan, as any
  account.
- **Seats.** The seats of an organization's entitlement (its tier's `seats`, or the product's,
  with add-on seats) count members, not devices. The payer assigns them to members, on the
  tab, in the admin UI or with `gono-cloud org assign`. A member with a seat holds the product
  as if the entitlement were its own: licence tokens for up to `member_devices` devices, the
  tier's services and quota. Tokens name the member's own account. When the member leaves or
  loses the seat, its devices keep the tokens they hold until they expire, services close at
  once, and the seat goes back to the organization. When an organization has fewer seats than
  it assigned (add-on seats ended, a tier with fewer seats), the latest assignments are taken
  back within a minute; a lapsed entitlement keeps its assignments for when it is renewed.
  Add-on seats bought or refunded while the organization's auto-renewal waits to charge its
  next period replace that renewal's order with one at what the seats cost now (asking for
  consent first when that is more than agreed to); a charge already under way is left to it.
- **Seat history.** The server keeps who held which seat of which organization and product,
  of which tier, from when to when, and why it ended: taken back, left, removed, reduced (fewer
  seats), lapsed (the organization's entitlement ended; the seat stays assigned, and a renewal
  opens a new period) or dissolved. The rows stay when the organization is dissolved, with the
  name it had, and go with the member's account. The payer sees the organization's history on
  the Organization tab, every account its own seats there (also of organizations it left), an
  admin the organization's on its page; `gono-cloud org show Acme` prints the latest and
  `gono-cloud org history alice` all of an account's, and the mini program's `GET organization`
  has them ([wechat-miniprogram.md](wechat-miniprogram.md)). Product plugins hear
  `member-joined`, `member-left`, `seat-assigned` and `seat-removed` ([plugins.md](plugins.md),
  "Events").
- **When a seat ends.** The file services a seat gave close like those of a plan of the
  member's own, and if the member still stores files through them its grace period of storage
  starts, with the same notices ([Quotas](#quotas), reason "service"): a seat given again, an
  entitlement of its own that opens them, or an admin's switch ends it. Licence-only products
  keep their rule: the devices' tokens run until they expire. The member is told by mail
  (`[smtp]`) when the seat was taken back, the member was removed, the organization has fewer
  seats, its entitlement lapsed or it was dissolved, once and within 7 days of the end (the
  janitor job of [Service grants](#service-grants), under the lease `service-grants`); leaving
  of its own accord sends none.
- **Its own and a seat.** A member that also holds an entitlement of the same product itself
  uses the better of the two at each moment: the one whose time runs, then the higher tier,
  then the one that runs longer; at a tie its own. The products tab says when a product comes
  "Through the organization …", and the account API and the mini program name the
  organization.
- **Bills.** An admin may make an organization postpaid for a product with meters, with one
  currency and an optional cap a month (the holder's page in the admin UI, or `gono-cloud org
  billing Acme --currency CNY --postpaid on --cap 500`, with `--product <slug>` when several
  products have meters; [Metered usage](#metered-usage)). Its members' usage of that product
  then goes on the organization's monthly bill of the product instead of their own credits or
  bills, the payer pays it (or has it charged as it is issued, [Automatic payment of
  bills](#automatic-payment-of-bills)), and while one is overdue every member's services of
  that product fall to their free tier (a member's own old bill does not count meanwhile). When
  a member leaves or is removed, the organization is dissolved or it is no longer postpaid for
  the product, the member pays its own usage again; the file services the organization's
  metering opened close unless something else opens them, and if the member stores files
  through them its grace period of storage starts ([Quotas](#quotas), reason "service"). The
  hour around such a change may be charged to either side ("Who pays an hour" under
  [Metered usage](#metered-usage)).
- **Deleting.** A member's deletion makes it leave. The payer's deletion is refused (on the
  account page, in the mini program, by an admin and by `gono-cloud user delete`) until it
  hands the organization over or dissolves it. Dissolving (the payer on the tab, an admin, or
  `gono-cloud org dissolve Acme --yes`) ends the organization's time without a refund and
  deletes its holder like an account: its orders, refunds and bills stay without the account
  for `[billing] retention_years`. An organization with a bill to be paid is not dissolved
  until it is paid.
- **Audit.** Every change is in the audit log of the accounts it touches (`organization.*`),
  with the account, the mini program, the admin or the CLI as actor. `gono-cloud org list` and
  `gono-cloud org show Acme` print the organizations, their members, seats, seat history and
  bills.

```sh
gono-cloud org create "Acme" --payer alice
gono-cloud org rename Acme "Acme Ltd"           # by its number or its name
gono-cloud org set-payer Acme bob               # bob joins if needed; alice stays a member
gono-cloud org assign Acme carol --product example-team
gono-cloud org unassign Acme carol --product example-team
gono-cloud org remove Acme carol                # a member, not the payer, with its seats
gono-cloud org history carol                    # the seats carol held, latest first
gono-cloud org dissolve Acme --yes
```

## Licences

Licence-only products sign their devices in to an account only to hold the product's licence: a
token that the server signs and the product checks offline, with the plan, the tier and its
features ([account-api.md](account-api.md)). Every server with an https `base_url` registers such
devices, with or without the relay; it issues licences only with a licence key:

```toml
[licence]
key_id = "cloud-2026-12"
```

```sh
sudo gono-cloud --config /etc/gono-cloud/config.toml licence keygen
sudo gono-cloud --config /etc/gono-cloud/config.toml licence public-key
sudo systemctl restart gono-cloud
```

- `keygen` makes `licence.key` next to the configuration (mode `0640`, the configuration's
  group) once, and refuses to replace it. `public-key` prints the key ID and the public key,
  which the products build in. `serve` refuses to start while `[licence]` names a key file that
  does not exist.
- **Back the key up** with the configuration, apart from the database. Products trust no other
  key, so losing it means new builds of every product. To rotate it, make a new key with a new
  `key_id` and `key_file` and switch once the products trust both ([account-api.md](account-api.md)
  5.3).
- **Entitlements** say until when an account has paid for a product, its plan and tier, and
  how many of its devices may hold a licence at once (the tier's seats). Grant a plan on the
  account's page of the admin UI, or with the CLI:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml user entitlement alice --product example-app --grant pro-year
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml user entitlement alice --product example-app --seats 10
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml user entitlement alice --product example-app
  ```

  A grant adds the plan's months or days from the later of now and the paid-up date, and the
  entitlement takes the plan's tier at once; seats an admin set stay while the tier does. The
  last command shows the entitlement, the devices and the grants.
- **Activation codes** grant a plan to whoever redeems them, in the product, on the account
  page or in the mini program ([account-api.md](account-api.md) 4). Make them in batches; the
  codes are printed once, as CSV, and the server keeps only their hashes:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml codes create --product example-app --plan pro-year --count 100 --batch launch-2026 > launch-2026.csv
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml codes list
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml codes show 7K3QD-M9X2P-4HTVA-0BWRE
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml codes disable launch-2026
  ```

  Keep the CSV file as safe as the codes are valuable: they never expire. A code of a plan that the
  configuration no longer names is refused, and stays unused until the plan is back. `disable`
  refuses a batch's unused codes (a leaked file) until `enable`. The admin UI's Codes tab lists the
  batches, disables and enables them, and looks a code up.
- **Tokens** are valid for `lifetime_days` (30 by default), never past the paid-up date plus
  `grace_days` (but for a perpetual licence, which has no paid-up date to stop at); devices ask
  for the next one after `renew_after_days` (7). A device removed on
  the account page or in the mini program frees its seat at once, and keeps working until its
  token expires.
- **Selling.** A `[products.<slug>.sale]` table puts a product on sale: its purchase page
  `/account/purchase/<product>` lists the plans with their prices, and the products tab links to
  it. Prices are lists per currency, of plan IDs and strings with at most two decimals, so that
  none is rounded; a plan without a price is not sold. The page shows the currency of `?currency=`
  when the sale has prices in it, else the first one a payment channel of the sale charges, else
  the first of the configuration. The optional offer has lower prices for plans bought from
  `starts` until `ends`, both with their offset, per currency too:

  ```toml
  [products.example-app.sale]
  terms_url = "https://example.com/terms"    # optional: the page links to it
  utc_offset = "+08:00"                      # times in reminders; the default is UTC
  channels = []                              # payment channels: ids of [payments.<id>]

  [products.example-app.sale.prices.CNY]
  basic-month = "28.80"
  pro-year = "198.80"

  [products.example-app.sale.prices.USD]
  pro-year = "29.99"

  [products.example-app.sale.offer]
  starts = 2027-01-15T00:00:00+08:00
  ends = 2027-04-15T00:00:00+08:00

  [products.example-app.sale.offer.prices.CNY]
  pro-year = "98.80"
  ```

  An account that pays a plan below its list price keeps that price for the plan and the currency
  for good, after a lapse too ([account-api.md](account-api.md) 8); the page marks such a price as
  the account's. Anyone may see the prices: signed out, the page shows what everyone pays now, with
  a button that signs in and comes back. The offer's end is given in the sale's `utc_offset` (as
  北京时间 in Chinese when it is `+08:00`), and the note names the periods that have an offer
  price. The masthead of the purchase page shows the product's `site_name`, and its tab title is
  the page's own, "Buy Example App".
  `gono-cloud config check` shows what is sold, times in UTC. Only licence-only
  products are sold, and only with `[licence]`. Each of `channels` must be a payment channel
  of `[payments.<id>]` ([plugins.md](plugins.md)) that charges one of the sale's currencies;
  buyers pay through them ([Payments](#payments)). Without one that the server runs, the page
  says that payment is not open and links to the redeem form.
  `/account/redeem` leads to that form too. A product page part, `_purchase.md` (see
  [Product pages](#product-pages)), adds text of the operator's to the purchase page, such as
  the refund rules.
- **Perpetual licences.** A perpetual plan sells its tier for good: the first purchase (or code,
  or admin grant) makes the account's licence of that tier, which never lapses; the update period
  it includes ends after `updates_months`. Buying the plan again while holding the licence renews
  the updates, from the end of the update period or from now once it ended, at the plan's price in
  `renewal_prices` (its list price again without one; no offer or kept price, coupons apply);
  the purchase page shows it as "Renew updates". Tokens carry `perpetual` and `updates_until`, the
  end of the update period, and the product decides which of its releases that covers
  ([account-api.md](account-api.md) 5.1). A subscription of a higher tier runs above the
  licence and falls back to it; the update time it interrupts resumes after it. A subscription
  of a lower tier gives no update time (a subscription gives nothing toward a perpetual plan):
  it runs after the update period, which ends before it, and an auto-renewal of the perpetual
  plan renews the updates when they end, not when the subscription does. A `full` refund of the order that made the licence takes it
  back; refunding a renewal takes back its update time.
  `templates/perpetual-licence` in the repository is a product to start from.
- **Upgrading a perpetual licence.** The holder of a licence of a lower tier sees each
  perpetual plan of a higher tier on the purchase page as an upgrade, for the difference of the
  two plans' list prices now, in the page's currency, never below 0: the licence's own plan
  counts at its list price, whatever was paid for it (an offer, a code, an admin's grant). The
  difference is the upgrade's list price: while the offer runs, the higher plan's offer price
  less the lower plan's list price is its offer, a coupon takes its share of the difference,
  and paying keeps no price. The licence moves to the higher tier at once, and the update
  period starts again with the higher plan's: the update time the lower licence has left is
  cut, not credited. Refunding the upgrade in `full` gives the lower licence back with its old
  update period. The order that made the lower licence, and those of its renewals whose update
  time had not run out when the upgrade was paid, are refunded only after the upgrade (refused
  as `refund_upgrade_first` before); a renewal whose update time had ended is refunded on its
  own. A lower plan without a price in the page's currency is no upgrade in that currency
  (`not_sold`), and the higher plan can still be bought at its price: then the higher licence
  counts and the lower one's update time waits behind the higher one's. A licence gives no
  credit toward a subscription, and a subscription none toward a perpetual plan (an upgrade to
  one without a lower licence is refused as `perpetual`). An auto-renewal of the lower plan's
  updates moves to the higher plan, as for any upgrade ("Upgrades" under
  [Auto-renewal](#auto-renewal)); it waits for the account's consent until the update period
  ends when the higher plan's renewal price is above the one agreed to.

  ```toml
  [products.example-app.plans.pro-licence]
  kind = "perpetual"
  tier = "pro"
  updates_months = 12

  [products.example-app.sale.prices.CNY]
  pro-licence = "398.00"

  [products.example-app.sale.renewal_prices.CNY]
  pro-licence = "128.00"                     # at most the list price
  ```
- **Tiers on the time line.** An account's time is a line of grants: the highest tier runs
  first, and lower ones resume after it. Buying a plan of a higher tier starts it at once and
  moves the rest after it; a lower tier starts when the higher one ends (a downgrade at the end
  of the period). The purchase page also offers each plan of a higher tier as an **upgrade**:
  what is left of the time paid for, in the same currency, is worth what it cost per day and
  is taken off the price ("credit"); credit beyond the price buys more time of the new plan,
  at its list price even when an offer or a coupon lowered the price. Time that cost nothing
  (codes, admin grants, trials) or was paid in another currency moves to the new tier,
  shortened by the ratio of the tiers' prices. Tokens end when the tier does, so devices take
  the next tier's at once. Currencies are never converted: the upgrade is
  sold in the page's currency, whatever the lower tier's time was paid in; only time paid in
  that currency is credit, and the ratio of the tiers' prices is taken from that currency's
  price list, the lowest price per day of each tier's plans; time of a tier without a price in
  it moves one to one (`config check` warns about such a tier). To upgrade time paid in another
  currency at its worth, the buyer picks that currency on the page.
- **Add-on seats.** `seat_prices` per currency and tier puts seats on sale on top of the
  tier's, per seat and month, prorated to the day until the current tier ends; they end then
  (or are extended by buying more), and devices may hold that many more licences. An account
  has at most 50 seats in all.

  ```toml
  [products.example-app.sale.seat_prices.CNY]
  basic = "3.00"
  pro = "6.00"
  ```
- **Coupons** take an amount or a percentage off the list price of plans, upgrades and codes to
  give (never add-on seats). The buyer pays the lowest of the coupon price, the offer price and
  a kept price, never two at once; a coupon that does not give the lowest is not used. Typing is
  forgiving (case, spaces, hyphens). A coupon is held while its order waits for payment, used
  when it is paid, and given back when it is not. Name them in the configuration, typed as
  their name:

  ```toml
  [products.example-app.coupons.spring]
  percent_off = 20                          # or amount_off = "5.00" with one currency
  plans = ["pro-year"]                      # optional: every plan when not given
  currencies = ["CNY"]                      # optional
  uses = 500                                # optional: orders in all
  per_account = 1                           # optional: orders per account
  starts = 2027-03-01T00:00:00+08:00        # optional
  ends = 2027-03-31T23:59:59+08:00          # optional
  ```

  or make random ones in batches, with the CLI or on the admin UI's Coupons page, which lists
  their uses and disables a batch:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml coupons create --product example-app --batch spring-mail --count 500 --percent-off 20 --per-account 1 --ends 2027-03-31T23:59:59+08:00 > spring-mail.csv
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml coupons list
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml coupons disable spring-mail
  ```
- **Codes to give.** An order may buy activation codes of a plan (up to 100) instead of time:
  once paid, the codes are on the order's page (`/account/orders/<id>`) for the buyer to hand
  out, and redeem as any code.
- **Orders and refunds.** The products tab lists the account's orders, each with its page. The
  admin UI's Sales tab lists every order and refunds one on its page; so does the CLI. A refund of
  an order paid through a channel the server runs goes through that channel and is recorded once
  the channel confirms it ([Payments](#payments)); "only record" (`--record-only`) records money
  given back some other way and moves none. `full` takes back what the order gave (its time, its
  seats, the price it kept, its unredeemed codes; refunding an upgrade gives the lower tier's time
  back), `keep` leaves it, `shrink` shortens a plan or an upgrade in proportion to the money given
  back. An order whose time a later upgrade took over as credit is refunded, whatever the effect,
  only after that upgrade is refunded in full. Without an amount, the refund is what the payment
  has left:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml orders list --status paid
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml orders show 42
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml orders refund 42 --effect full --reason "asked within 7 days"
  ```
- **Renewal reminders.** Five days before a subscription to a product on sale ends (a free trial
  too, which the mail names as such), its account is told once per end: the products tab and the
  purchase page say so, and the server mails the account's address (in Chinese and English, the
  end given in the sale's `utc_offset`, with the link to the purchase page). For a perpetual
  licence the mail says that its updates end soon instead, five days before its update period
  ends; the licence itself does not end. Time of a lower tier that runs after the update period
  (a subscription beside the licence) is told of again before it ends, as a subscription. The
  mail needs `[smtp]` and is sent by the background cleanup, at most 100 messages every ten
  minutes; a message that cannot be sent is tried again ten minutes later. Accounts without an
  address are told on their pages only. For a subscription that renews automatically, a WeChat
  that accepted `renewal_reminder` (or `renewal_price`, while a higher price waits for consent)
  gets the reminder in the mini program too, with or without `[smtp]`.

## Payments

Orders are paid through payment channels: plugins of `[payments.<id>]`, the official WeChat
Pay and Alipay channels or channels of the operator's ([plugins.md](plugins.md), which has the
settings and keys of each). A sale takes the channels its `channels` names, in that order:

```toml
[payments.wechat-pay]
plugin = "builtin:wechat-pay"
currencies = ["CNY"]
http_hosts = ["api.mch.weixin.qq.com"]
[payments.wechat-pay.settings]
mchid = "1900000000"
serial_no = "5157F09EFDC096DE15EBE81A47057A7232F1B8E1"
appid = "wx0000000000000000"
platform_key_id = "PUB_KEY_ID_0000000000000000000000000000"
[payments.wechat-pay.keys]
merchant = "keys/wechatpay/apiclient_key.pem"
platform = "keys/wechatpay/pub_key.pem"
api-v3 = "keys/wechatpay/api-v3.key"

[payments.alipay]
plugin = "builtin:alipay"
currencies = ["CNY"]
http_hosts = ["openapi.alipay.com"]
[payments.alipay.settings]
app_id = "2021000000000000"
[payments.alipay.keys]
app = "keys/alipay/app_private_key.pem"
alipay = "keys/alipay/alipay_public_key.pem"

[products.example-app.sale]
channels = ["wechat-pay", "alipay"]
terms_url = "https://example.com/terms"
```

Keep the key files in `/etc/gono-cloud/keys`, owned by root, group `gono-cloud`, mode `0640`.
`serve`, `config check` and `plugin reload` warn about a key file every user of the host may
read; they say nothing about one the group may read, since `0640 root:gono-cloud` is the setup
above. The official channels are built into the binary (`builtin:wechat-pay`,
`builtin:alipay`) and have no `plugin_sha256`: they come with the binary, whose release is what
the operator checks; a plugin file of the operator's is pinned by its hash
([plugins.md](plugins.md)).

- **Buying.** The purchase page says how to pay ("One-time payment through WeChat Pay or
  Alipay.") in each currency a channel of the sale charges, and leads each plan, add-on seats
  and codes to give to a checkout page. Above its pay button the checkout page says what is
  bought, its price, until when it runs if paid now, that the order waits 30 minutes for its
  payment, and where the refund rules are, with a box to tick to agree to the terms of sale
  when the sale has `terms_url`. A payment is a single one unless the buyer chooses
  auto-renewal below.
- **Methods by client.** A computer's browser gets QR codes and the channels' own pages; a
  phone's browser the channels' pages (WeChat Pay's H5 or its QR code); WeChat's own browser
  none, with a note to open the page in the phone's browser; the mini program the channels
  that pay through `wx.requestPayment` ([wechat-miniprogram.md](wechat-miniprogram.md)).
- **The order's page** (`/account/orders/<id>`) shows the QR code while the order waits, with
  "I have paid" (which asks the channel at once) and "Cancel the order" (which closes it at the
  channel too); it turns to "Paid" by itself when the payment arrives. A buyer coming back from
  a channel's page lands there, and the page asks the channel. An order that costs nothing (a
  coupon or an upgrade's credit covers it) is paid at once, without a channel.
- **Notifications.** Channels report to `<base_url>/gono/v1/payments/<id>/notify` (any method,
  at most 64 KiB, no sign-in): `base_url` must be the public `https` address, and the reverse
  proxy must pass that path through. The plugin verifies each notification; the server then
  checks each report against its order (the number, the amount, the currency, a transaction
  that paid no other order) and fulfils the order once. The audit log records the payment
  (`order.paid`) and what was refused (`payment.mismatch`, `payment.duplicate`). A payment of
  an order that was closed meanwhile still fulfils it: the money is taken.
- **The watcher.** Every 30 seconds the server asks the channels about orders that have waited
  2 minutes or more, then less and less often (up to every 30 minutes), and closes each order
  at its channel and here once its 30 minutes are over. It also asks again about refunds that
  a channel has not confirmed yet, from 5 minutes on and less and less often (up to every 6
  hours), under the same refund number, which channels treat as the same refund.
- **Refunds.** A refund on the admin UI or with `orders refund` asks the order's channel first,
  under a refund number of its own (`R…`); it is recorded when the channel confirms it, in its
  answer, a notification or the watcher's check, and once only. While one waits, no other
  refund of the order can start. A refund the channel refuses is recorded nowhere, and the
  order's page says why. A refund made in the channel's own console is recorded as the channel
  reports it, with the time kept. An order of a channel the server no longer runs is refunded
  "only recorded", after giving the money back there. The audit log records each refund
  (`order.refunded`) and each request to a channel (`order.refund_asked`) with the admin's
  name, also for orders of deleted accounts (as records of no account).
- **Testing.** The channels' sandboxes take test payments: point the channel at the sandbox
  (Alipay's `gateway` setting) on a test server, never on the one that takes real payments.
  `gono-cloud plugin test` runs a plugin against recorded exchanges ([plugins.md](plugins.md)).

### Auto-renewal

A channel that signs mandates (WeChat Pay with `[payments.wechat-pay.settings.papay]`, the
委托代扣 of [plugins.md](plugins.md#auto-renewal-委托代扣)) lets buyers renew a plan
automatically: the channel charges each period on the server's request until either side
cancels. Nothing else needs configuring; a sale offers it in each currency such a channel of
its `channels` charges.

- **Offering it.** The purchase page adds "Auto-renewal through WeChat Pay." to the ways to
  buy. The checkout page of a plan that costs something, for an account that does not renew
  the product already, has a second form below the one-time payment: the first charge (now,
  with a coupon if one was given, for the first period only), the price of each later period,
  the next charge's date and the channel, that a higher price is charged only after the
  account accepts it, how to cancel (the account page or the mini program; the time paid
  stays), the refund rules, and a box to tick, unticked, to agree to auto-renewal. A trial
  with `trial_mandate = true` and `converts_to` is offered the same way, with nothing charged
  now; cancelling during the trial ends it at once.
- **Signing.** The buyer pays the first period and signs at once at the channel (for WeChat
  Pay, in the same payment); the mandate is active once the channel reports it signed, in a
  notification or when the buyer comes back ("I have signed"). A signing not finished within
  a day is dropped; a mandate signed while its first period was never paid ends.
- **The renewal job.** Every minute one instance (the `mandates` job lease) looks at the
  mandates due. Three days before the time paid ends it places the next period's order at what
  the account pays then (the list price, a running offer or a price it kept, never a coupon),
  tells the buyer through the channel where the channel asks for that (WeChat Pay's 预扣费通知,
  sent between 07:00 and 22:00 China time), and charges it from one day before the end, and
  not before the channel allows. A paid charge extends the subscription like any order and
  the product's plugin hears `order-paid`. A failed charge is tried again 6 hours later, then
  twice as long each time, with a mail each time; after 4 failures auto-renewal ends with a
  mail, and the time paid runs out. Mails need `[smtp]` and an address on the account.
- **A higher price** (a changed list price, an offer that ended) is never charged without the
  account's consent: auto-renewal waits, mails the account, and shows the new price with
  "Accept the new price" on the purchase page and in the mini program. The reminder 5 days
  before the end already checks the price, so it asks for the consent instead of quoting the
  old price. Without acceptance it
  ends when the time paid ends, with a mail. A lower price is simply charged. A plan no longer
  sold in the currency ends auto-renewal.
- **Upgrades.** An upgrade paid while auto-renewal renews a plan of a lower tier (both
  perpetual licences, or neither) moves auto-renewal to the upgrade's plan. If what the
  account pays for that plan now is not above the price it agreed to, it renews at that price
  from then on, with a mail and the mini program's `renewal_changed`. If it is higher, auto-renewal waits for the account's consent as
  for any higher price (mail, mini program message, "Accept the new price"), and ends when the
  time paid ends without it (for a perpetual licence, when its update period ends); a plan not
  sold in auto-renewal's currency ends it. A renewal order of the lower plan waiting for its
  charge is closed; one whose charge the channel already took up waits for the channel's
  answer and, paid, renews as it was placed. A full refund of the upgrade moves auto-renewal
  back to the plan and the price it had before, with a mail and `renewal_changed`, if it still
  renews the upgrade's
  plan; a partial refund leaves it on the higher plan. Two upgrades are refunded latest first,
  each moving it back one step. The audit log records `mandate.plan_changed`.
- **Cancelling.** "Cancel auto-renewal" on the purchase page or in the mini program ends it at
  once, at the channel too (asked again every hour until it confirms); the time paid stays.
  Cancelling at the channel (in WeChat) is reported and ends it here, with a mail. Deleting
  an account cancels its auto-renewals; the deletion page lists them.
- **The reminder** mailed before a subscription ends says, for one that renews automatically,
  when and how much is charged and where to cancel.
- **In the mini program.** With the `renewal_*` templates of `[wechat.templates]`
  ("Subscription messages" under [WeChat](#wechat)), a WeChat bound to the account that accepted
  them gets the reminder, each paid charge (once per period), each failed one, a higher price
  that waits for consent and the end of auto-renewal, beside the mails. Ends the account chose
  (cancelling it, deleting the account) are told neither way.
- **Admins** see an account's auto-renewals on its page in the admin UI ("Auto-renewal": the
  product and plan, the channel, the price of a period and a higher one waiting for consent,
  where it stands, the next charge, when it was made, signed and ended and why, the failed
  charges and the orders it paid) and cancel a live one there; so does the CLI:

  ```sh
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml mandates list --account alice
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml mandates show 12
  sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml mandates cancel 12
  ```

  Cancelling ends it as `admin` at once and at the channel too (a running server asks the
  channel again until it confirms; the CLI loads the channel's plugin), tells the account by
  mail and in the mini program, and keeps the time paid. The audit log records
  `mandate.cancelled` by `admin` (with the admin's address) or `cli`.
- **Organizations.** The payer signs auto-renewal of an organization's plan on the
  Organization tab's checkout (or in the mini program with `organization: true`), with the same
  terms. Each period's price includes the add-on seats the organization holds then, at their
  price a month, and the charge renews them with the plan, so a higher price (more seats, a
  changed seat price) waits for the payer's consent like any other. Mails and mini program
  messages about it go to the payer. Handing the organization over ends its auto-renewal (and
  its automatic payment of bills) at once, at the channel too, as `payer_changed`, and mails
  the payer before, who signed them: the new payer signs again; dissolving it ends them too.
  A trial with `trial_mandate = true` needs auto-renewal for an organization as for an account.
- **Events.** The product's plugin hears `mandate-created`, `mandate-cancelled` and
  `mandate-charge-failed` ([plugins.md](plugins.md#events)); the audit log records
  `mandate.signed`, `mandate.cancelled`, `mandate.ended`, `mandate.charge_failed`,
  `mandate.price_changed`, `mandate.price_accepted`, `mandate.plan_changed` (an upgrade, or its
  refund) and `mandate.renewal_replaced` (add-on seats changed while a renewal waited for its
  charge).

### Automatic payment of bills

An account postpaid for a product with meters ([Metered usage](#metered-usage)) may have each
monthly bill of that product charged as soon as it is issued, through a channel that signs
mandates whose amounts vary (WeChat Pay with `bills_plan_id` in
`[payments.wechat-pay.settings.papay]`, a 委托代扣 template of non-fixed amounts,
[plugins.md](plugins.md#auto-renewal-委托代扣)). A channel that charges a fixed amount only is
not offered. Nothing else needs configuring: the product's sale offers it in the currency of
the account's bills of the product through those of its `channels`. Each product with meters
has its own bills, so each has its own automatic payment, with its own cap and channel;
signing, charging, failing or cancelling one leaves the others alone.

- **Signing.** The Billing tab of a product an account is postpaid for (and the Organization
  tab, for the organization's bills, to its payer: a panel for each such product) has an
  "Automatic payment of bills" panel, named after the product when several have meters: the
  channel, a cap per bill (the postpaid cap for the product, or a lower one; without a
  postpaid cap any amount above zero) and a box to tick, unticked, to agree to its terms:

  > I agree that each monthly bill of this account is charged automatically through the
  > payment channel I choose, as soon as it is issued, if it is not above the cap I set here.
  > A bill above the cap, or one whose charge fails, is not charged again: I pay it myself on
  > its page before it is due. I can cancel automatic payment here at any time; nothing is
  > charged after that.

  For an organization it says "this organization" and adds that it ends when someone else
  becomes the payer. The mandate is signed alone (nothing is paid now): for WeChat Pay in the
  mini program, in WeChat's own browser or a phone's browser with H5; a computer's browser
  cannot sign it. It is active once the channel reports it signed or the signer comes back
  ("I have signed"); a signing not finished within a day is dropped. An account has one at
  most for each product with meters.
- **Collecting.** A bill of its product issued while it is active is charged through it if
  its amount is not above the cap: the mail of the issued bill says so (or that the bill is above the cap
  and is paid on its page), the bill's page says "Being charged automatically" and takes no
  payment meanwhile, and the renewal job (lease `mandates`) places the bill's order, tells
  the buyer through the channel where it asks for that and charges it. A paid charge pays the
  bill like a payment on its page ("Paid automatically"). A bill whose collection did not
  start when it was issued (an error, or a server that stopped) is taken up by the metering
  job's next pass.
- **Failures.** A refused or failed charge is not tried again: the bill goes back to its page
  ("The automatic charge failed: pay it here"), the account is mailed with its due date, and
  the overdue rules apply as to any bill. Two bills in a row that could not be charged end
  automatic payment, with a mail.
- **Cancelling.** "Cancel automatic payment" on the panel or in the mini program ends it at
  once, at the channel too; bills already paid stay paid, and a bill whose charge had not
  started is paid on its page. A charge the channel already took up is not dropped: the bill
  waits ("Being charged automatically") for the channel's answer, paid by the charge or back on
  its page once the channel says it was not paid. Cancelling at the channel ends it here with
  a mail. Deleting the account, handing an organization over and dissolving it end it too.
- **Admins** see it among the account's mandates ("Bills, up to ¥500.00 each") and cancel it
  there or with `gono-cloud mandates cancel`, as auto-renewal.

### Store channels

A store channel sells through an app store or the mini program's virtual payment: the store
takes the money, and the server takes the store's receipts. `[payments.<id>.skus]` maps the
store's product IDs to a product and plan:

```toml
[payments.huawei-iap]
plugin = "plugins/huawei-iap.wasm"
plugin_sha256 = "9f2c..."
currencies = ["CNY"]
http_hosts = ["orders-drcn.iap.cloud.huawei.com.cn"]
[payments.huawei-iap.skus]
"example.basic.month" = { product = "example-app", plan = "basic-month" }
"example.pro.year" = { product = "example-app", plan = "pro-year" }
```

- **Receipts.** The account's device (with its app password) or the mini program (with its
  session) sends the store's receipt to `POST <base_url>/gono/v1/payments/<id>/receipts` (at
  most 64 KiB; [account-api.md](account-api.md)). The plugin verifies it with the store; each
  purchase it holds is taken once: an order of the channel at the store's amount, paid at
  once, which grants the plan's time. A receipt another account sent first is refused.
- **Plans, never upgrades**: a receipt is an order of kind `plan` of the SKU's
  plan. A SKU of a higher tier's plan runs at once on the time line, and the lower tier's time
  resumes after it; the server credits nothing and cuts nothing, since the store charged its
  own price, and it sells no add-on seats or codes to give. An upgrade with credit is bought on
  the server's own purchase page; a store that prorates an upgrade itself reports the new SKU
  as a purchase of its plan.
- **Notifications** of the store (renewals, refunds) come to the channel's notify route. A
  renewal is the account's whose receipt started the subscription. For a subscription nobody
  sent a receipt for, it is the account the store's data names, when the plugin reads one
  (`store-purchase.account` in [plugins.md](plugins.md): an id the app set when the buyer paid,
  such as Apple's `appAccountToken`) and the account exists; otherwise it waits until somebody
  sends the receipt. A purchase the store refunded or revoked in full is refunded here in
  full, which takes its time back; a partial refund leaves the time and is noted in the audit
  log. A purchase the store reinstates (such as Apple's refund reversed) is granted again,
  with a new order.
- **Units, family sharing and test purchases.** A purchase of several units grants the plan
  that many times. One the buyer holds through family sharing is granted and booked at 0.
  A purchase in the store's test environment is taken only with `sandbox = true` in
  `[payments.<id>]`, for a test server; without it, like a purchase of a kind this server does
  not know, it is not taken and is logged ([plugins.md](plugins.md), "Configuration").
- A store's product ID the table does not map is answered `unknown_sku` and logged.

## Product pages

`[pages]` serves public pages of the products the configuration names, written by the operator as
Markdown files: what a product's buyers read on the server's own domain, such as its home, its
plans, how to cancel a renewal, customer service and the subscription terms. Payment providers
ask to see such pages on the domain that takes the payments.

```toml
[pages]
dir = "pages"                  # relative to this file: /etc/gono-cloud/pages
```

```text
/etc/gono-cloud/pages/
  example-app/
    index.md                   # /products/example-app
    pro.md                     # /products/example-app/pro
    cancel.md                  # /products/example-app/cancel
    cancel.en.md               # the same for a visitor who reads English
    _purchase.md               # shown on /account/purchase/example-app
    _footer.md                 # below every page above and the purchase page
```

- **Addresses.** `<product>/index.md` is `/products/<product>`, `<product>/<page>.md` is
  `/products/<product>/<page>`. A page name is `a-z`, `0-9` and `-`, at most 64 characters,
  not starting with `-`. A folder of a product the configuration does not name is not served.
- **Languages.** `<page>.zh.md` or `<page>.en.md` is taken for a visitor of that language (the
  language of the other pages), then `<page>.md`.
- **Parts.** A file whose name starts with `_` is no page of its own. `_purchase.md` is shown at
  the bottom of the product's purchase page, signed in or out; `_footer.md` below every page of
  the product and below its purchase page, for the seller's name, address and ICP filing.
- **Markdown** (CommonMark) with tables and strikethrough. The first level-1 heading is the
  page's title. Raw HTML is shown as text, and links go only to `https`, `http`, `mailto` and
  paths of this server; images come only from this server. A page cannot carry scripts, styles
  or forms.
- **Changes** show at once: the files are read on every request, no restart. A file larger than
  256 KiB, or a missing one, answers `404`. Keep the folder readable by the service user and
  writable only by root, like the configuration.
- The pages are part of the web UI and need `[files_ui]` on. Anyone may read them; a signed-in
  visitor keeps the menu of their account. The masthead and the tab titles show the product's
  `site_name` instead of the server's, such as "Cancel auto-renewal – Example App"; account
  pages keep the server's. `gono-cloud config check` shows the folder.

## Logs

The server logs to the journal:

```sh
journalctl -u gono-cloud -f                 # follow
journalctl -u gono-cloud --since today
```

Every request is logged at level `info` with its method, path, status, duration and client
address. Credentials never are: headers are not logged, query values are dropped and Login Flow
tokens and the tickets of WeChat's QR links (`/q/...`) in paths are replaced by `<redacted>`.
`logging.level` sets the level of Gono Cloud's own messages (`warn` drops the request lines);
dependencies log only warnings and errors. For debugging, the `GONO_CLOUD_LOG` environment
variable replaces the whole filter, for example `GONO_CLOUD_LOG=info,sqlx=debug` (set it in a
drop-in, see above). `logging.file` writes to a file instead of standard output; under systemd
the file must be in a writable path.

The request lines carry client addresses. Where network logs must be kept for six months
(Cybersecurity Law of the PRC, art. 21), keep the journal (`MaxRetentionSec=` and
`SystemMaxUse=` in `journald.conf`) and the reverse proxy's access logs that long, and not much
longer; the server's audit log keeps its records for 180 days by itself.

## Upgrading

Read the [changelog](../crates/server/CHANGELOG.md) of the new release first. Then download its
`cloud.server.sh` and run it without `--base-url`:

```sh
curl -fsSLo cloud.server.sh https://gono.dev/cloud.server.sh   # the newest server release
sudo sh cloud.server.sh
```

To upgrade to a particular release instead, download the script from that release
(`https://github.com/gonolab/gono.cloud/releases/download/server-v<version>/cloud.server.sh`).

The script checks that the new binary accepts the existing configuration and the database
(`gono-cloud config check --database`, run as the service user: what `serve` checks before it
migrates the database), stops the service, copies the database to
`/var/lib/gono-cloud/backups/<time>-<old version>/`, replaces the binary and the service file
and starts the service again. When a check fails it stops before the old server does, and
changes nothing. The server applies database migrations when it starts. The configuration and
the files are not touched, and old backups are never deleted: remove them yourself once the new
version runs well.

The script copies only a SQLite database. **Back up a MySQL database with `mysqldump` before
the upgrade** ([The database](#the-database) under Backup and restore): once the new version
has migrated it, the dump is the only way back.

Downgrading is not supported once a newer version has migrated the database: an older server
refuses to start on it, and so does its `config check --database`, which its install script
runs before it changes anything. To go back, stop the service, restore the database from the
backup taken before the upgrade (see [Restoring](#restoring)) and the configuration the older
release read, then install the older release:

```sh
sudo systemctl stop gono-cloud
# restore /var/lib/gono-cloud/backups/<time>-<older version>/gono-cloud.db, or the MySQL dump, as described below
sudo sh cloud.server.sh --version <older version>   # the cloud.server.sh of any release
```

The backup directory is named after the version that was installed when it was taken. A
configuration is read strictly: an older release refuses the settings it does not know, so keep
a copy of the configuration of the release you upgrade from.

A release before 4.0.0 cannot read the database of 4.0.0 or later at all.

Changes made since the upgrade are lost from the database; `rescan --all` picks up the files
uploaded in the meantime.

Without the script: stop the service, back up the database, replace `/usr/local/bin/gono-cloud`
and the unit file with the ones from the new archive, run `systemctl daemon-reload` and start
the service.

### Upgrading from 3.x

4.0.0 starts with a new database schema, and the database of a 3.x server cannot be migrated to
it: 4.0 is installed fresh. The install script of 4.0.0 and later stops, without changing
anything, when it finds a 3.x server, and the server, `gono-cloud config check --database` and
every command that would migrate the database refuse a database of 3.x. The configuration keeps
working and the files stay, but accounts, app passwords, licences, entitlements, activation
codes and file metadata (ids, favorites, locks) start anew. 4.0 has no products of its own:
the products the server knows, and their plans, come from `[products.<slug>]`
([Products](#products)). To start over:

1. Stop the service: `sudo systemctl stop gono-cloud`.
2. Move the database and the data directory away, and keep them until the new installation
   works:

   ```sh
   sudo mkdir /var/lib/gono-cloud/3.x
   sudo sh -c 'mv /var/lib/gono-cloud/gono-cloud.db* /var/lib/gono-cloud/data /var/lib/gono-cloud/3.x/'
   ```

   (`storage.data_dir` and `db.path` in the configuration say where they are, if you moved
   them.) With MySQL, move only the data directory away, and either create a new, empty
   database for 4.0 and point `db.url` at it ([Setting up MySQL](#setting-up-mysql), steps 1
   to 3), or keep the database and rename its 3.x tables, which 4.0 then leaves alone. To give
   every table of the database the prefix `todel_`, sqlx's `_sqlx_migrations` included, print
   the statement and run it (as an account that may alter and drop the tables):

   ```sh
   mysql -N -h 127.0.0.1 -u root -p -e "SET SESSION group_concat_max_len = 1000000;
     SELECT CONCAT('RENAME TABLE ', GROUP_CONCAT(CONCAT('\`', TABLE_NAME, '\` TO \`todel_',
     TABLE_NAME, '\`') SEPARATOR ', '), ';') FROM information_schema.TABLES
     WHERE TABLE_SCHEMA = 'gono_cloud'" > rename-3x.sql
   mysql -h 127.0.0.1 -u root -p gono_cloud < rename-3x.sql
   ```

   On MySQL 8, drop the one check constraint that keeps its name when its table is renamed:
   `ALTER TABLE todel_users DROP CHECK users_created_via;` (`init` names any table or
   constraint that still takes a name 4.0 needs). The renamed tables stay in the database, in
   its backups too, until you drop them.
3. Declare the products the server is to know in `/etc/gono-cloud/config.toml`
   ([Products](#products)): a product it does not know is a remote one, so a licence-only
   product needs `class = "licence-only"` before its devices sign in again.
4. Run the new install script without `--base-url`, from a terminal: it keeps the configuration,
   finds no database, creates one with a new admin account (`--admin`, `admin` by default) as a
   fresh install does, and starts the service. With MySQL, first create the tables and the
   first admin account in the database with the new release's binary, from its archive
   ([Installing by hand](#installing-by-hand)), as the service user: `sudo -u gono-cloud
   ./gono-cloud --config /etc/gono-cloud/config.toml init`; then run the install script.
5. Turn the admin account's services on and create the other accounts again
   ([Managing accounts](#managing-accounts)). Sign the Nextcloud clients and devices in again:
   their app passwords and licences are gone. Grant entitlements again, or hand out new
   activation codes ([Licences](#licences)).
6. Bring the files back, through a client, or by copying an account's files from the old data
   directory into its new one (owned by the service user) and running `rescan` for it. The files
   of the account with id `<n>` are in `files/<n>/` of a data directory; `user list` shows the
   new ids.

### Upgrading from 1.x or 2.x

2.0.0 and 3.0.0 each start with a new database schema, and the database of an earlier server
cannot be migrated to it: there were no production deployments to carry over. The install
script of 3.0.0 and later stops, without changing anything, when it finds a 1.x or 2.x server
with its database (the one of 2.0.0 and later stops for 1.x), and the server refuses to start
on such a database. The configuration keeps working, apart from the admin path below, and the
files stay, but accounts, app passwords and file metadata (ids, favorites, locks) start anew. To
start over:

1. Stop the service: `sudo systemctl stop gono-cloud`.
2. Move the database and the data directory away, and keep them until the new installation
   works (`2.x` here; name the directory after the old version):

   ```sh
   sudo mkdir /var/lib/gono-cloud/2.x
   sudo sh -c 'mv /var/lib/gono-cloud/gono-cloud.db* /var/lib/gono-cloud/data /var/lib/gono-cloud/2.x/'
   ```

   (`storage.data_dir` and `db.path` in the configuration say where they are, if you moved them.)
3. From 2.x: remove `path = "/apps/manage"` from `[admin]` in `/etc/gono-cloud/config.toml`. The
   install script of 2.0 wrote it, and 3.0.0 refuses every path below `/apps`; without it the
   admin UI lives at `/manage/`.
4. Run the new install script without `--base-url`, from a terminal: it keeps the configuration,
   finds no database, creates one with a new admin account (`--admin`, `admin` by default) as a
   fresh install does, and starts the service.
5. Turn the admin account's services on (from 3.0.0 every new account starts without them) and
   create the other accounts again ([Managing accounts](#managing-accounts)). Sign the Nextcloud
   clients and devices in again: their app passwords are gone.
6. Bring the files back, through a client, or by copying an account's files from the old data
   directory into its new one (owned by the service user) and running `rescan` for it. The files
   of the account with id `<n>` are in `files/<n>/` of a data directory; `user list` shows the
   new ids.

Configurations written by the install script of 1.0 to 1.2 set `admin.path = "/gono-admin"`,
which still works; the admin UI otherwise lives at `/manage/` (see the changelog).

## Backup and restore

A complete backup consists of:

- the configuration, `/etc/gono-cloud/config.toml`, and the key of two-step verification next
  to it, `/etc/gono-cloud/two-factor.key` (keep it apart from copies of the database; it also
  encrypts the secrets of S3 access keys), and the licence key, `/etc/gono-cloud/licence.key`,
  if the server issues licences ("Licences" above);
- what the configuration names beside it: the secret files (`password_file`, `secret_file` and
  the like), the key files of payment channels and product plugins (`keys`, for example under
  `/etc/gono-cloud/keys`), the plugin files pinned by `plugin_sha256`, and the `[pages]`
  directory. Without them the server does not start, or its channels and pages are gone;
- the database, `/var/lib/gono-cloud/gono-cloud.db` (or the MySQL database): accounts, app
  passwords, file metadata (ids, ETags, favorites, locks) and the instance id;
- the data directory, `/var/lib/gono-cloud/data/`: the users' files, and in `deleted/` those of
  deleted accounts until `storage.deleted_retention_days` ends ("Deleted accounts").

### The database

The database is SQLite in WAL mode: committed changes may still sit in the write-ahead log,
`gono-cloud.db-wal`, next to it. **Copying `gono-cloud.db` alone while the server runs can
produce a backup that misses recent changes or is corrupt.** Use one of these:

- **While the server runs**, with SQLite's online backup, which writes a consistent snapshot to
  a single file (needs the `sqlite3` command line tool, for example `apt install sqlite3`):

  ```sh
  sudo -u gono-cloud mkdir -p /var/lib/gono-cloud/backups
  sudo -u gono-cloud sqlite3 /var/lib/gono-cloud/gono-cloud.db \
    ".backup '/var/lib/gono-cloud/backups/gono-cloud-$(date +%Y%m%d).db'"
  ```

  Run it as the service user, as shown: SQLite may need to create the database's shared-memory
  file, which must belong to the service user. Then copy the backup file wherever your backups
  go. `VACUUM INTO '<file>'` gives the same result in a compacted file.
- **With the server stopped**: stop the service, copy `gono-cloud.db` and, if it exists,
  `gono-cloud.db-wal` together, start the service. This is what the install script does before
  an upgrade.

A **MySQL** database is backed up with `mysqldump`, while the server runs: `--single-transaction`
reads every table in one consistent snapshot without locking the server out, and `--hex-blob`
writes the byte strings (paths, digests, keys) in hex:

```sh
mysqldump --single-transaction --hex-blob --default-character-set=utf8mb4 \
  -h 127.0.0.1 -u gono -p gono_cloud > gono-cloud-$(date +%Y%m%d).sql
```

To restore it, create an empty database as in [Setting up MySQL](#setting-up-mysql), load the
dump with `mysql --default-character-set=utf8mb4 -h 127.0.0.1 -u gono -p gono_cloud < <file>`
with the service stopped, and continue with `rescan --all` below.

### The files

Back up the data directory with any file-level tool (restic, Borg, rsync, a file system
snapshot). Files that change during the backup may be captured in an intermediate state, as
with any live file server; a file system snapshot (LVM, ZFS, Btrfs) avoids that.

Back up the database first and the files right after it. Files that change in between do not
matter: `rescan` reconciles the metadata with the files after a restore.

### Restoring

1. Stop the service: `sudo systemctl stop gono-cloud`.
2. Put back the configuration, then the data directory, owned by the service user:
   `sudo chown -R gono-cloud:gono-cloud /var/lib/gono-cloud/data`.
3. Put back the database as `/var/lib/gono-cloud/gono-cloud.db`, owned by `gono-cloud` with mode
   `0640`, and delete any `gono-cloud.db-wal` and `gono-cloud.db-shm` left next to it from the
   replaced database. A `-wal` file from the same backup (a copy taken with the server stopped)
   belongs next to it. A MySQL dump goes into an empty database (see above).
4. Reconcile the metadata with the restored files, as the service user:
   `sudo -u gono-cloud gono-cloud --config /etc/gono-cloud/config.toml rescan --all`, then
   `quota recount` the same way, for what the chunks of unfinished uploads hold.
5. Start the service: `sudo systemctl start gono-cloud`.

Clients notice changed ETags and synchronize. Devices keep their app passwords as long as the
restored database has them.

## Files changed outside Gono Cloud: rescan

The data directory belongs to the server, and clients see changes only when they go through
WebDAV. After changing files directly (over SSH, Samba, rsync, or by restoring a backup), run
`rescan` as the service user:

```sh
gono rescan alice --dry-run           # show what would change (alias from above)
gono rescan alice --path Photos/2024  # only this folder of alice's files
gono rescan --all                     # every account
gono rescan --all --checksums         # also compute the MD5s that are missing
```

`rescan` adds metadata for new files and folders, removes it for missing ones, gives changed
files new ETags, recomputes folder sizes and what the account stores ([Quotas](#quotas)), and
renames names that are not Unicode NFC to NFC. It
may run while the server runs; connected clients learn about the changes through notify_push
within a few seconds, others at their next poll.

The server records the MD5 of every file it writes: it is the file's checksum for the Nextcloud
clients (`oc:checksums`) and its ETag in the S3 API. Files changed outside Gono Cloud, and
files written by an earlier version, have none until `rescan --checksums` reads them (once);
with `--dry-run` it only counts them. An MD5 is recorded only if the file is still the version
that was read, so it is safe while the server runs.

## Uninstalling

```sh
sudo sh cloud.server.sh --uninstall
```

This stops and removes the service and the binary. The configuration, the database, the files,
the upgrade backups, the logs and the service user stay, so that nothing is lost by accident.
Remove them yourself when you no longer need them:

```sh
sudo rm -r /etc/gono-cloud /var/lib/gono-cloud
sudo userdel gono-cloud
```

A data directory chosen with `--data-dir` is wherever `storage.data_dir` in the configuration
points.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| The service does not start | `journalctl -u gono-cloud -n 50` shows why. Validate the configuration with `config check`. |
| "Request blocked" after submitting a form in the browser | The browser's origin does not match `server.base_url`; see [reverse-proxy.md](reverse-proxy.md). |
| "this command runs as root, but ... belongs to user id ..." | Run the command as the service user: `sudo -u gono-cloud gono-cloud ...`. |
| "Read-only file system" or "Permission denied" for a data directory outside `/var/lib/gono-cloud` | Allow it with `ReadWritePaths=` in a drop-in, and make it owned by `gono-cloud`. |
| Files copied into the data directory do not appear in clients | Run `rescan` for that user. |
| Clients do not get changes in real time | The proxy must pass WebSocket upgrades on `/push/ws`; see [reverse-proxy.md](reverse-proxy.md#checking-the-setup). |
