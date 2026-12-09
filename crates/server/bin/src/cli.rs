//! Command line definition.

use std::{num::NonZeroU32, path::PathBuf, str::FromStr};

use clap::{Args, Parser, Subcommand};
use gono_server_core::{
    Permission, Username,
    services::{self, Service},
};

/// Gono Cloud: a self-hosted WebDAV file server compatible with Nextcloud clients.
#[derive(Debug, Parser)]
#[command(name = "gono-cloud", version, propagate_version = true)]
pub struct Cli {
    /// Path to the configuration file.
    #[arg(
        long,
        short = 'c',
        global = true,
        env = "GONO_CLOUD_CONFIG",
        default_value = "config.toml",
        value_name = "PATH"
    )]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the HTTP server until SIGTERM or Ctrl-C. With `relay.enabled`, the relay runs too.
    Serve,

    /// Run only the relay of `[relay]` until SIGTERM or Ctrl-C, on a host that does not run
    /// `serve`.
    ///
    /// Devices reach each other through the relay when they cannot connect directly. `serve`
    /// already runs it when `relay.enabled` is true; this command is for running it on a host
    /// of its own. It reads the same configuration file and needs `relay.enabled = true`, but
    /// neither the database nor the data directory.
    Relay,

    /// Create the database, apply migrations and create the first admin account.
    Init(InitArgs),

    /// Inspect the configuration file.
    #[command(subcommand)]
    Config(ConfigCommand),

    /// Manage user accounts.
    #[command(subcommand)]
    User(UserCommand),

    /// Manage app passwords, the credentials devices sign in with.
    #[command(subcommand)]
    AppPassword(AppPasswordCommand),

    /// Manage the devices registered for remote access.
    #[command(subcommand)]
    Device(DeviceCommand),

    /// The licence key, which signs the licences the account API issues (`[licence]`).
    #[command(subcommand)]
    Licence(LicenceCommand),

    /// Activation codes: batches of codes, each granting a plan of a licence-only product once.
    #[command(subcommand)]
    Codes(CodesCommand),

    /// Coupons: codes typed at checkout that take an amount or a percentage off.
    #[command(subcommand)]
    Coupons(CouponsCommand),

    /// Orders of products on sale, and their refunds.
    #[command(subcommand)]
    Orders(OrdersCommand),

    /// Mandates, per product: auto-renewals of a plan and automatic payment of postpaid bills.
    #[command(subcommand)]
    Mandates(MandatesCommand),

    /// Organizations: a payer and members, who get seats of the products it buys.
    #[command(subcommand)]
    Org(OrgCommand),

    /// Manage the S3 API: access keys and buckets.
    #[command(subcommand)]
    S3(S3Command),

    /// Plugins: WebAssembly components of payment channels and products (docs/plugins.md).
    #[command(subcommand)]
    Plugin(PluginCommand),

    /// Storage quotas: what accounts store, their quotas, and the grace periods of those over
    /// them (`[quota]`, the tiers' `quota`).
    #[command(subcommand)]
    Quota(QuotaCommand),

    /// Re-read files that were changed directly in the data directory.
    ///
    /// The data directory belongs to the server. After changing files behind its back (SSH,
    /// Samba, rsync, ...), run this command so that clients see the changes: entries that
    /// appeared get metadata, entries that disappeared lose it, changed files get new ETags,
    /// folder sizes are recomputed, and names that are not Unicode NFC are renamed to NFC
    /// (never over an existing entry). The changes are logged, so clients and notify_push
    /// pick them up. It may run while the server is running.
    Rescan(RescanArgs),
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Username of the first admin account.
    #[arg(long, value_name = "USERNAME", default_value = "admin")]
    pub admin: Username,

    /// Display name of the admin account. Defaults to the username.
    #[arg(long, value_name = "NAME")]
    pub display_name: Option<String>,

    #[command(flatten)]
    pub password: PasswordSource,
}

/// Where a new web login password comes from. It is never accepted as a command line argument,
/// which would expose it in the process list and shell history.
#[derive(Debug, Clone, Copy, Args)]
pub struct PasswordSource {
    /// Read the web login password from the first line of standard input instead of prompting
    /// on the terminal.
    #[arg(long)]
    pub password_stdin: bool,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Validate the configuration file and print the effective settings.
    Check {
        /// Also check the database against the configuration, without changing it: what
        /// `serve` checks before it migrates the database, such as products and plans of a 3.x
        /// database that the configuration must declare first (docs/deployment.md, "Upgrading
        /// from 3.x to 4.0"). Run it as the service user.
        #[arg(long)]
        database: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum UserCommand {
    /// Create a user account. The web login password is prompted for or read from stdin.
    Add {
        /// Name of the new account.
        username: Username,

        /// Display name. Defaults to the username.
        #[arg(long, value_name = "NAME")]
        display_name: Option<String>,

        /// Grant access to the web admin UI.
        #[arg(long)]
        admin: bool,

        #[command(flatten)]
        password: PasswordSource,
    },

    /// List user accounts.
    List,

    /// Turn two-step verification of a user off, for example after a lost phone without
    /// recovery codes. The account signs in with its password alone until it turns it on
    /// again, and its devices have no remote access until then.
    ResetTwoFactor {
        /// Account whose two-step verification is reset.
        username: Username,
    },

    /// Delete a user account with its app passwords, sessions and metadata.
    ///
    /// The user's files are moved to `<data_dir>/deleted/`, so that a new account can never
    /// inherit them, and the running server erases them after `storage.deleted_retention_days`
    /// (7 by default). The account's audit records and orders stay for their own retention. The
    /// last enabled admin cannot be deleted.
    Delete {
        /// Account to delete.
        username: Username,
    },

    /// Replace the web login password of a user.
    SetPassword {
        /// Account whose password changes.
        username: Username,

        #[command(flatten)]
        password: PasswordSource,
    },

    /// Allow a disabled user to sign in again.
    Enable {
        /// Account to enable.
        username: Username,
    },

    /// Block a user from signing in. Existing app passwords stop working too. The last enabled
    /// admin cannot be disabled.
    Disable {
        /// Account to disable.
        username: Username,
    },

    /// Grant a user access to the web admin UI.
    Promote {
        /// Account to make an admin.
        username: Username,
    },

    /// Withdraw a user's access to the web admin UI. The last enabled admin cannot be demoted.
    Demote {
        /// Admin account to turn into an ordinary account.
        username: Username,
    },

    /// Show or change the services a user may use. New accounts have none.
    ///
    /// The services are `files` (the web file UI), `webdav` (WebDAV and the other endpoints of
    /// Nextcloud clients), `s3` (the S3 API), `direct` (remote access for devices, with the relay
    /// at the limited rate) and `relay` (the relay at the full rate; turns `direct` on). Without
    /// --enable or --disable, prints which are on; --disable applies after --enable, so
    /// `--enable all --disable s3` turns on all but S3. A running server applies a change to the next
    /// request, and to open control channels and relay connections within 30 seconds.
    Services {
        /// Account whose services are shown or changed.
        username: Username,

        /// Services to turn on, separated by commas, or `all`.
        #[arg(long, value_name = "LIST")]
        enable: Option<ServiceList>,

        /// Services to turn off, separated by commas, or `all`.
        #[arg(long, value_name = "LIST")]
        disable: Option<ServiceList>,
    },

    /// List the third-party identities (WeChat, Google, GitHub) a user signs in with.
    Identities {
        /// Account whose identities are listed.
        username: Username,
    },

    /// Unbind a user's identity of a provider (`wechat`, `google` or `github`), of every realm
    /// (also of a WeChat mini program configured before). Unbinding WeChat signs its mini
    /// program out. The last way in of an account without a web login password is kept: set
    /// one first with `user set-password`.
    Unlink {
        /// Account whose identity is unbound.
        username: Username,

        /// `wechat`, `google` or `github`.
        #[arg(value_parser = parse_provider)]
        provider: gono_server_core::identities::Provider,
    },

    /// Show a user's entitlement to a product, with its devices and grants, or grant more.
    ///
    /// `--grant <plan>` adds a plan of the product's configuration (`[products.<slug>.plans]`),
    /// its calendar months or days counted from the paid-up date while it lies ahead and from
    /// now otherwise. `--seats` sets how many devices may hold a licence at once (1 to 50; a new
    /// entitlement has those of its tier). Each change is written to the audit log.
    Entitlement {
        /// Account whose entitlement is shown or changed.
        username: Username,

        /// The product, for example `example-app`.
        #[arg(long)]
        product: String,

        /// Add a grant of this plan of the product, for example `year`.
        #[arg(long, value_name = "PLAN")]
        grant: Option<String>,

        /// Set the number of seats.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(i64).range(1..=50))]
        seats: Option<i64>,
    },

    /// List a user's billing accounts of metered usage, one per product with meters it was
    /// charged for or an admin opened: currency, credits, prepaid or postpaid with its
    /// cap, whether its metered services are limited, and its bills to be paid. An
    /// organization's holder account lists the organization's.
    Billing {
        /// Account whose billing accounts are listed.
        username: Username,
    },

    /// Change the name clients show for a user.
    SetDisplayName {
        /// Account whose display name changes.
        username: Username,

        /// New display name: not empty, at most 255 characters, no control characters.
        display_name: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AppPasswordCommand {
    /// Create an app password and print it once.
    Add {
        /// Account the app password belongs to.
        username: Username,

        /// Name shown in listings, for example the device name.
        #[arg(long)]
        label: String,

        /// Mount a directory of the user's storage into the client's view, as
        /// `<MOUNT>=<STORAGE>:<view|full>`, for example `/Photos=/Media/Photos:view`. Repeat
        /// for several mounts; mount paths must not be nested inside each other. Without any
        /// `--scope` the app password gets full access to the user's whole storage
        /// (`/=/:full`).
        #[arg(long = "scope", value_name = "MOUNT=STORAGE:PERM")]
        scopes: Vec<ScopeArg>,

        /// Expire the app password after this many days. By default it never expires.
        #[arg(long, value_name = "DAYS")]
        expires_in_days: Option<NonZeroU32>,
    },

    /// List the app passwords of a user (never their values).
    List {
        /// Account whose app passwords are listed.
        username: Username,
    },

    /// Revoke an app password.
    Delete {
        /// Account the app password belongs to.
        username: Username,

        /// Id of the app password, as shown by `app-password list`.
        id: i64,
    },
}

#[derive(Debug, Subcommand)]
pub enum S3Command {
    /// Manage S3 access keys.
    #[command(subcommand)]
    Key(S3KeyCommand),

    /// Manage S3 buckets: folders of a user's tree that S3 clients reach by name.
    #[command(subcommand)]
    Bucket(S3BucketCommand),
}

#[derive(Debug, Subcommand)]
pub enum S3KeyCommand {
    /// Create an access key and print its secret once.
    Create {
        /// Account the key belongs to.
        username: Username,

        /// Name shown in listings, for example the application that uses the key.
        #[arg(long)]
        label: String,

        /// Grant access to one bucket, as `<NAME>` or `<NAME>:<view|full>` (default `full`).
        /// Repeat for several buckets. Without any `--bucket` the key gets full access to every
        /// bucket of the account, present and future, and may create and delete buckets.
        #[arg(long = "bucket", value_name = "NAME[:PERM]")]
        buckets: Vec<BucketGrantArg>,

        /// Expire the key after this many days. By default it never expires.
        #[arg(long, value_name = "DAYS")]
        expires_in_days: Option<NonZeroU32>,
    },

    /// List the access keys of a user (never their secrets).
    List {
        /// Account whose keys are listed.
        username: Username,
    },

    /// Revoke an access key.
    Delete {
        /// Account the key belongs to.
        username: Username,

        /// Id of the key, as shown by `s3 key list`.
        id: i64,
    },
}

#[derive(Debug, Subcommand)]
pub enum S3BucketCommand {
    /// List the buckets of a user.
    List {
        /// Account whose buckets are listed.
        username: Username,
    },

    /// Create a bucket with a new folder `<s3.bucket_folder>/<NAME>`.
    Create {
        /// Account the bucket belongs to.
        username: Username,

        /// Bucket name: 3 to 63 characters from a-z, 0-9 and '-', unique on this server.
        name: String,
    },

    /// Make an existing folder a bucket. Its files become objects at once.
    Bind {
        /// Account the folder belongs to.
        username: Username,

        /// Bucket name: 3 to 63 characters from a-z, 0-9 and '-', unique on this server.
        name: String,

        /// The folder, relative to the user's storage root, for example `/Photos`.
        folder: String,
    },

    /// Set what anonymous requests may read in a bucket. Takes effect only while
    /// `s3.allow_anonymous` is true.
    Set {
        /// Account the bucket belongs to.
        username: Username,

        /// Bucket name.
        name: String,

        /// `private` (nothing), `acl` (objects uploaded with the public-read ACL) or
        /// `public-read` (every object).
        #[arg(long, value_name = "MODE")]
        anonymous: AnonymousArg,

        /// Let anonymous requests list the bucket (`--list`) or not (`--no-list`, the
        /// default). Listings show every key, private ones included.
        #[arg(long, overrides_with = "no_list")]
        list: bool,

        /// Do not let anonymous requests list the bucket.
        #[arg(long)]
        no_list: bool,
    },

    /// Remove a bucket. Its folder and files stay where they are.
    Unbind {
        /// Account the bucket belongs to.
        username: Username,

        /// Bucket name.
        name: String,
    },
}

/// The provider of `user unlink`.
fn parse_provider(value: &str) -> Result<gono_server_core::identities::Provider, String> {
    gono_server_core::identities::Provider::parse(value)
        .ok_or_else(|| format!("{value:?} is not a provider: wechat, google or github"))
}

/// A comma-separated list of services (`webdav,s3`, `all`), the value of `user services
/// --enable` and `--disable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceList(pub Vec<Service>);

impl FromStr for ServiceList {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let services = services::parse_list(value).map_err(|err| err.to_string())?;
        if services.is_empty() {
            return Err(
                "expected one or more of files, webdav, s3, direct, relay, or all".to_owned(),
            );
        }
        Ok(Self(services))
    }
}

/// One `--bucket <NAME>[:<view|full>]` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketGrantArg {
    /// Bucket name.
    pub name: String,
    /// Access level.
    pub permission: Permission,
}

impl FromStr for BucketGrantArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, permission) = match value.split_once(':') {
            Some((name, permission)) => (name, permission.parse().map_err(|err| format!("{err}"))?),
            None => (value, Permission::Full),
        };
        if name.is_empty() {
            return Err("expected <NAME> or <NAME>:<view|full>".to_owned());
        }
        Ok(Self {
            name: name.to_owned(),
            permission,
        })
    }
}

/// The anonymous access of a bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnonymousArg(pub gono_server_core::s3::Anonymous);

impl FromStr for AnonymousArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse()
            .map(Self)
            .map_err(|err: gono_server_core::Error| err.to_string())
    }
}

#[derive(Debug, Subcommand)]
pub enum DeviceCommand {
    /// List the devices of a user that are registered for remote access, revoked ones included.
    List {
        /// Account whose devices are listed.
        username: Username,
    },

    /// Revoke a device for good, for example one that was lost or stolen.
    ///
    /// The device's key can never be registered again on this server, its credential stops
    /// working, the relay disconnects it, and the account's other devices forget it, on the
    /// local network as well. A running server picks the revocation up within seconds. This
    /// cannot be undone: the command asks for the device's short ID first, or, without a
    /// terminal, needs `--confirm` with the full endpoint ID again.
    Revoke {
        /// Account the device belongs to.
        username: Username,

        /// The device's endpoint ID: 64 hex digits, as shown by `device list`.
        endpoint_id: String,

        /// The same endpoint ID again, to revoke without being asked.
        #[arg(long, value_name = "ENDPOINT_ID")]
        confirm: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// Print what a plugin is: its world, version, exports, imports and SHA-256.
    ///
    /// The plugin is a component file or `builtin:<name>`. It is loaded as the server loads it,
    /// without keys, settings or HTTP hosts; pin a file with the printed hash
    /// (`plugin_sha256`). Needs no configuration file.
    Check {
        /// A component file, or `builtin:<name>`.
        plugin: String,
    },

    /// Call a plugin with the recorded inputs of a fixture, and compare what it returns.
    ///
    /// The fixture (JSON, see docs/plugins.md) gives the plugin's settings, keys and HTTP hosts,
    /// the HTTP exchanges to replay, and the calls with what they should return. The plugin's
    /// store is in memory and nothing reaches the network. Fails when an answer differs from
    /// its `expect`. Needs no configuration file.
    Test {
        /// A component file, or `builtin:<name>`.
        plugin: String,

        /// The fixture file.
        fixture: PathBuf,
    },

    /// Load the plugins of the configuration, then make the running servers reload them.
    ///
    /// Every server of the database re-reads its configuration file's plugins within five
    /// seconds: the `[payments.*]` channels and the products' `plugin`, `plugin_sha256`,
    /// `allow_grant`, `http_hosts`, `keys` and `settings` (plans and prices need a restart). It
    /// replaces them all at once, or keeps the old ones when one does not load; calls under way
    /// finish with the plugins they started with. SIGHUP does the same for one server.
    Reload,
}

#[derive(Debug, Subcommand)]
pub enum LicenceCommand {
    /// Make the licence key of `licence.key_file` and print its ID and public key.
    ///
    /// The key signs every licence; products build its public key in, by the ID of
    /// `licence.key_id`. It is made once and never replaced: back it up apart from the
    /// database, since a lost key means new builds of every product that trusts it. Run this as
    /// root when the configuration directory belongs to root: the key then gets the group of
    /// the configuration file, so that the service can read it, and nobody else.
    Keygen,

    /// Print the ID and public key of the licence key, to build into products.
    PublicKey,
}

#[derive(Debug, Subcommand)]
pub enum CodesCommand {
    /// Make a batch of activation codes and print them as CSV: `code,product,plan,batch`.
    ///
    /// The codes are printed this once: the database keeps only their digests, so redirect the
    /// output to a file and keep it like money. Each code grants the plan once, to the account
    /// that redeems it on the account page, in the WeChat mini program or in the product's app.
    /// Codes never expire; `codes disable` stops a batch's unused ones.
    Create {
        /// The licence-only product the codes grant, for example `example-app`.
        #[arg(long)]
        product: String,

        /// The plan of the product each code grants, for example `year`.
        #[arg(long, value_name = "PLAN")]
        plan: String,

        /// How many codes (1 to 10000).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=10_000))]
        count: u32,

        /// A new name for the batch: 1 to 64 of a-z, 0-9, '.', '_' and '-', for example
        /// `2027-launch`. The grants of its codes name it.
        #[arg(long, value_name = "NAME")]
        batch: String,
    },

    /// List the batches: product, plan, codes redeemed of all, when made, whether disabled.
    List,

    /// Show what the server knows of a code: its batch, and whether and when it was redeemed,
    /// by which account.
    Show {
        /// The code, with or without hyphens.
        code: String,
    },

    /// Disable a batch: its codes that were not redeemed are refused from now on, as if they
    /// did not exist. Grants made already stay.
    Disable {
        /// The batch's name.
        batch: String,
    },

    /// Enable a disabled batch again.
    Enable {
        /// The batch's name.
        batch: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CouponsCommand {
    /// Make a batch of coupons and print them as CSV: `coupon,product,batch`.
    ///
    /// Each coupon takes `--percent-off` or `--amount-off` off the list price of the product's
    /// plans, upgrades and codes to give (never add-on seats). The buyer pays the lowest of the
    /// coupon price, the offer price and a kept price, never combined. The coupons stay
    /// readable: `coupons show <batch>` lists them again, the admin UI too.
    Create {
        /// The product on sale they are for, for example `example-app`.
        #[arg(long)]
        product: String,

        /// A new name for the batch: 1 to 64 of a-z, 0-9, '.', '_' and '-'.
        #[arg(long, value_name = "NAME")]
        batch: String,

        /// How many coupons (1 to 10000).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=10_000))]
        count: u32,

        /// A percentage off, 1 to 100.
        #[arg(
            long,
            value_name = "PERCENT",
            conflicts_with = "amount_off",
            required_unless_present = "amount_off"
        )]
        percent_off: Option<i64>,

        /// An amount off, `5.00`, in the currency `--currency` names.
        #[arg(long, value_name = "AMOUNT", requires = "currency")]
        amount_off: Option<String>,

        /// The currency they apply to, `CNY`; every currency when not given.
        #[arg(long, value_name = "CODE")]
        currency: Option<String>,

        /// A plan they apply to; repeat for more. Every plan when not given.
        #[arg(long = "plan", value_name = "PLAN")]
        plans: Vec<String>,

        /// How many orders may use each coupon in all.
        #[arg(long, value_name = "N")]
        uses: Option<i64>,

        /// How many orders of one account may use each coupon.
        #[arg(long, value_name = "N")]
        per_account: Option<i64>,

        /// When they start to apply: `2027-01-15T00:00:00+08:00`.
        #[arg(long, value_name = "DATETIME")]
        starts: Option<String>,

        /// When they stop: `2027-01-31T23:59:59+08:00`.
        #[arg(long, value_name = "DATETIME")]
        ends: Option<String>,
    },

    /// List the batches with their terms and uses, and the coupons of the configuration.
    List,

    /// Print the coupons of a batch as CSV, with how often each was used.
    Show {
        /// The batch's name.
        batch: String,
    },

    /// Disable a batch: its coupons no longer apply. Orders that used them keep their price.
    Disable {
        /// The batch's name.
        batch: String,
    },

    /// Enable a disabled batch again.
    Enable {
        /// The batch's name.
        batch: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum MandatesCommand {
    /// List the latest mandates, newest first.
    ///
    /// Each shows its product and the plan it renews; a mandate of bills shows `<product>
    /// bills`, with its cap as its price.
    List {
        /// Only those of this account.
        #[arg(long, value_name = "USERNAME")]
        account: Option<Username>,

        /// Only those in this state: `pending` (waiting for its signature), `active`,
        /// `awaiting_consent` (to a higher price), `cancelled` or `ended`.
        #[arg(long, value_name = "STATE")]
        state: Option<String>,

        /// How many (1 to 1000).
        #[arg(long, value_name = "N", default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },

    /// Show a mandate: what it pays (a plan or the bills), its state and the orders it paid.
    Show {
        /// Its number in the list (`12`) or the one its payment channel knows (`M…`).
        mandate: String,
    },

    /// Cancel a live mandate as an admin.
    ///
    /// It is cancelled at its payment channel too (a running server asks the channel again
    /// until it confirms), and the account is told by mail, of an auto-renewal in the mini
    /// program too. The time already paid stays; later bills are paid by hand.
    Cancel {
        /// Its number in the list (`12`) or the one its payment channel knows (`M…`).
        mandate: String,
    },
}

/// `gono-cloud org ...`. An organization is named by its number (`12`) or its exact name.
#[derive(Debug, Subcommand)]
pub enum OrgCommand {
    /// List the organizations with their payers and members.
    List,

    /// Show an organization: its payer, holder account, members, seats, seat history and bills.
    Show {
        /// Its number or its name.
        org: String,
    },

    /// List the seats organizations gave an account, latest first, also those of organizations
    /// it left or that were dissolved: from when to when, and why each ended.
    History {
        /// The account.
        username: Username,
    },

    /// Create an organization with its payer, its first member. The payer manages it on the
    /// account page.
    Create {
        /// Its name: 1 to 64 characters.
        name: String,

        /// The account that pays for it; it must belong to no organization.
        #[arg(long, value_name = "USERNAME")]
        payer: Username,
    },

    /// Rename an organization.
    Rename {
        /// Its number or its name.
        org: String,

        /// The new name.
        name: String,
    },

    /// Make another account the payer: a member, or an account of no organization, which
    /// joins it. The payer before stays a member.
    SetPayer {
        /// Its number or its name.
        org: String,

        /// The new payer.
        username: Username,
    },

    /// Remove a member (not the payer) with its seats.
    Remove {
        /// Its number or its name.
        org: String,

        /// The member.
        username: Username,
    },

    /// Assign a seat of a product the organization holds to a member.
    Assign {
        /// Its number or its name.
        org: String,

        /// The member.
        username: Username,

        /// The product, which `organizations = true` sells to organizations.
        #[arg(long)]
        product: String,
    },

    /// Take a seat back from a member.
    Unassign {
        /// Its number or its name.
        org: String,

        /// The member.
        username: Username,

        /// The product.
        #[arg(long)]
        product: String,
    },

    /// Set the organization's billing account for metered usage: its currency, and postpaid
    /// monthly bills with an optional cap a month, which its members' usage goes on.
    Billing {
        /// Its number or its name.
        org: String,

        /// The product with meters whose billing account changes; needed when several products
        /// have meters, each paid for on its own.
        #[arg(long, value_name = "SLUG")]
        product: Option<String>,

        /// Open the billing account in this currency, for example `CNY`.
        #[arg(long, value_name = "CODE")]
        currency: Option<String>,

        /// `on` or `off`: postpaid monthly bills.
        #[arg(long, value_name = "ON|OFF")]
        postpaid: Option<String>,

        /// The cap a month of postpaid bills, for example `500.00`; `none` for no cap.
        #[arg(long, value_name = "AMOUNT")]
        cap: Option<String>,
    },

    /// Dissolve an organization: its members leave, its time ends without a refund, its
    /// orders and bills stay anonymized. Refused while one of its bills is to be paid.
    Dissolve {
        /// Its number or its name.
        org: String,

        /// Confirm it.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum OrdersCommand {
    /// List the latest orders, newest first.
    List {
        /// Only orders of this status: `pending`, `paid`, `refunded` or `closed`.
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,

        /// How many (1 to 1000).
        #[arg(long, value_name = "N", default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..=1000))]
        limit: i64,
    },

    /// Show an order with its refunds.
    Show {
        /// The order's number.
        id: i64,
    },

    /// Refund a paid order. An order paid through a payment channel (`[payments.*]`) is
    /// refunded through it: the money goes back there, and the refund is recorded once the
    /// channel confirms it (a running server asks the channel again until it does).
    /// `--record-only` records a refund given back outside the channel, which moves no money.
    ///
    /// `--effect full` takes back what the order gave (its time, add-on seats, kept price,
    /// unredeemed codes; refunding an upgrade gives the lower tier's time back), `keep` leaves
    /// it, `shrink` shortens a plan or upgrade in proportion to the money given back.
    Refund {
        /// The order's number.
        id: i64,

        /// The money given back, `9.90`; all that the payment has left when not given.
        #[arg(long, value_name = "AMOUNT")]
        amount: Option<String>,

        /// `full`, `keep` or `shrink`.
        #[arg(long, value_name = "EFFECT")]
        effect: String,

        /// Why, for the books (at most 255 bytes).
        #[arg(long, value_name = "TEXT")]
        reason: String,

        /// Only record it: the money was given back outside the payment channel.
        #[arg(long)]
        record_only: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum QuotaCommand {
    /// Show what an account stores, its quota and where the quota comes from, and its grace
    /// period. Without an account, list the accounts in a grace period.
    Show {
        /// Account to show.
        username: Option<Username>,
    },

    /// Give an account a quota of its own, which wins over its plans' and `[quota] default`,
    /// or take it away with `none`.
    Set {
        /// Account whose quota is set.
        username: Username,

        /// The quota, such as `500 GB` or `2 TiB`, or `none`.
        #[arg(value_name = "SIZE")]
        size: String,
    },

    /// Rebuild what accounts store from the file rows and the chunks of unfinished uploads.
    ///
    /// The server keeps it up to date on every write and delete. Run this after restoring the
    /// database from a backup, and after `rescan` when files were changed behind the server's
    /// back. It may run while the server is running.
    Recount {
        /// Only this account.
        #[arg(long, value_name = "NAME")]
        account: Option<Username>,
    },

    /// Delete what is beyond the quota of accounts whose grace period ended.
    ///
    /// For every such account (or only --account) it lists the unfinished uploads, and then
    /// the files, least recently modified first, until the account fits its quota (all of them
    /// when its file services ended). Nothing is deleted without --yes. With --yes they are
    /// deleted for good, not moved to a trash; a file written since the list was made stays.
    /// Every account cleaned up is audited as `quota.cleaned` and told by mail when `[smtp]` is
    /// on. Neither the server nor the web UI ever runs it.
    Cleanup {
        /// Only this account.
        #[arg(long, value_name = "NAME")]
        account: Option<Username>,

        /// Only list what would be deleted.
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,

        /// Delete what is listed.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct RescanArgs {
    /// Account to rescan.
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    pub username: Option<Username>,

    /// Only rescan this directory, relative to the user's storage root.
    #[arg(long, value_name = "PATH", conflicts_with = "all")]
    pub path: Option<String>,

    /// Rescan every account.
    #[arg(long)]
    pub all: bool,

    /// Report what would change without changing anything.
    #[arg(long)]
    pub dry_run: bool,

    /// Also compute the MD5 of every file that has none yet (files written before MD5s were
    /// recorded, or changed outside Gono Cloud), which is their S3 ETag and Nextcloud checksum.
    /// Reads every such file once.
    #[arg(long)]
    pub checksums: bool,
}

/// One `--scope <MOUNT>=<STORAGE>:<view|full>` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeArg {
    /// Path in the client's view, starting with `/`.
    pub mount_path: String,
    /// Path in the user's storage, starting with `/`.
    pub storage_path: String,
    /// Access level of the mount.
    pub permission: Permission,
}

impl FromStr for ScopeArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const FORMAT: &str =
            "expected <MOUNT>=<STORAGE>:<view|full>, for example /Photos=/Media:view";
        let (paths, permission) = value.rsplit_once(':').ok_or(FORMAT)?;
        let (mount_path, storage_path) = paths.split_once('=').ok_or(FORMAT)?;
        if !mount_path.starts_with('/') || !storage_path.starts_with('/') {
            return Err(format!("both paths must start with '/'; {FORMAT}"));
        }
        let permission = permission.parse().map_err(|err| format!("{err}"))?;
        Ok(Self {
            mount_path: mount_path.to_owned(),
            storage_path: storage_path.to_owned(),
            permission,
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("gono-cloud").chain(args.iter().copied()))
    }

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn config_path_defaults_and_overrides() {
        let cli = parse(&["serve"]).unwrap();
        // GONO_CLOUD_CONFIG may be set in the environment running the tests.
        if std::env::var_os("GONO_CLOUD_CONFIG").is_none() {
            assert_eq!(cli.config, PathBuf::from("config.toml"));
        }

        let cli = parse(&["config", "check", "--config", "/etc/gono-cloud/config.toml"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("/etc/gono-cloud/config.toml"));
        assert!(matches!(
            cli.command,
            Command::Config(ConfigCommand::Check { database: false })
        ));
        let cli = parse(&["config", "check", "--database"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Config(ConfigCommand::Check { database: true })
        ));
    }

    #[test]
    fn init_validates_the_admin_name() {
        let cli = parse(&["init", "--password-stdin"]).unwrap();
        let Command::Init(args) = cli.command else {
            panic!("expected init");
        };
        assert_eq!(args.admin.as_str(), "admin");
        assert!(args.password.password_stdin);

        assert!(parse(&["init", "--admin", "Not Valid"]).is_err());
    }

    #[test]
    fn passwords_are_not_accepted_as_arguments() {
        assert!(parse(&["init", "--password", "hunter22"]).is_err());
        assert!(parse(&["user", "add", "alice", "--password", "hunter22"]).is_err());
    }

    #[test]
    fn app_password_scopes_parse() {
        let cli = parse(&[
            "app-password",
            "add",
            "alice",
            "--label",
            "phone",
            "--scope",
            "/Photos=/Media/Photos:view",
            "--scope",
            "/Inbox=/Inbox:full",
            "--expires-in-days",
            "30",
        ])
        .unwrap();
        let Command::AppPassword(AppPasswordCommand::Add {
            scopes,
            expires_in_days,
            ..
        }) = cli.command
        else {
            panic!("expected app-password add");
        };
        assert_eq!(
            scopes,
            [
                ScopeArg {
                    mount_path: "/Photos".into(),
                    storage_path: "/Media/Photos".into(),
                    permission: Permission::View,
                },
                ScopeArg {
                    mount_path: "/Inbox".into(),
                    storage_path: "/Inbox".into(),
                    permission: Permission::Full,
                },
            ]
        );
        assert_eq!(expires_in_days.map(NonZeroU32::get), Some(30));

        for bad in [
            "/Photos:view",
            "/a=/b",
            "/a=/b:admin",
            "a=/b:view",
            "/a=b:full",
        ] {
            assert!(
                parse(&[
                    "app-password",
                    "add",
                    "alice",
                    "--label",
                    "x",
                    "--scope",
                    bad
                ])
                .is_err(),
                "{bad}"
            );
        }
        assert!(
            parse(&[
                "app-password",
                "add",
                "alice",
                "--label",
                "x",
                "--expires-in-days",
                "0"
            ])
            .is_err()
        );
    }

    #[test]
    fn rescan_needs_a_user_or_all() {
        assert!(parse(&["rescan"]).is_err());
        assert!(parse(&["rescan", "alice", "--all"]).is_err());
        assert!(parse(&["rescan", "--all", "--path", "/Photos"]).is_err());
        assert!(parse(&["rescan", "--all"]).is_ok());
        assert!(parse(&["rescan", "alice", "--path", "Photos/2024"]).is_ok());
        assert!(parse(&["rescan", "--all", "--dry-run"]).is_ok());
    }

    #[test]
    fn every_user_subcommand_parses() {
        for args in [
            &["user", "add", "alice", "--display-name", "Alice", "--admin"][..],
            &["user", "list"],
            &["user", "delete", "alice"],
            &["user", "set-password", "alice", "--password-stdin"],
            &["user", "enable", "alice"],
            &["user", "disable", "alice"],
            &["user", "promote", "alice"],
            &["user", "demote", "alice"],
            &["user", "set-display-name", "alice", "Alice Example"],
            &["app-password", "list", "alice"],
            &["app-password", "delete", "alice", "7"],
        ] {
            assert!(parse(args).is_ok(), "{args:?}");
        }
        assert!(parse(&["user", "set-display-name", "alice"]).is_err());
    }
}
