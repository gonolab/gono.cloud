//! Domain error types.
//!
//! Library crates report failures with these typed errors. Only the binary crate wraps them in
//! `anyhow` to add context for the operator.

use std::{fmt, io, path::PathBuf};

use crate::types::Username;

/// Result alias for fallible domain operations.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors raised by domain operations (database, users, passwords).
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A database query or connection failed.
    #[error("database error")]
    Database(#[from] sqlx::Error),

    /// Applying or verifying the schema migrations failed.
    #[error("database migration failed")]
    Migration(#[from] sqlx::migrate::MigrateError),

    /// The database file does not exist and the caller did not ask to create it.
    #[error(
        "database file {} does not exist; run `gono-cloud init` to create it",
        path.display()
    )]
    DatabaseMissing {
        /// Configured database path.
        path: PathBuf,
    },

    /// The MySQL database holds no Gono Cloud schema and the caller did not ask to create one.
    #[error(
        "MySQL database {database} holds no Gono Cloud schema; run `gono-cloud init` to create it"
    )]
    DatabaseUninitialized {
        /// The database named by `db.url`.
        database: String,
    },

    /// `init` found a MySQL database without Gono Cloud's schema whose tables or constraints
    /// take names the schema needs.
    #[error(
        "MySQL database {database} holds no Gono Cloud schema, but names that Gono Cloud's \
         schema needs are taken: {names}; rename or drop those tables and constraints \
         (RENAME TABLE, ALTER TABLE ... DROP CHECK or DROP FOREIGN KEY), or give Gono Cloud a \
         database of its own"
    )]
    DatabaseForeign {
        /// The database named by `db.url`.
        database: String,
        /// The tables and constraints that take the schema's names, the first few of them.
        names: String,
    },

    /// The database server, or a setting of the database, is not supported.
    #[error("unsupported database: {0}")]
    DatabaseUnsupported(String),

    /// The database was created by a release before 4.0.0 (3.x or earlier, or a build of 4.0
    /// before its release): 4.0.0 started the schema anew, and cannot migrate it.
    #[error(
        "the database was created by Gono Cloud 3.x or earlier, whose schema this release cannot \
         migrate: 4.0.0 started with a new database schema and is installed fresh, in a new \
         database or, with MySQL, next to the 3.x tables renamed (see \"Upgrading from 3.x\" in \
         docs/deployment.md). Nothing was changed"
    )]
    DatabaseOfEarlierSchema,

    /// The database met a migration that this release does not have: a newer release migrated
    /// it.
    #[error(
        "the database was migrated by a newer release of Gono Cloud (migration {version}, which \
         this release does not have), and an older release cannot run on it: run that release or \
         a newer one, or restore the backup taken before the upgrade. Nothing was changed"
    )]
    DatabaseNewer {
        /// The first applied migration that this release does not have.
        version: i64,
    },

    /// A migration the database met differs from this release's, or did not finish.
    #[error(
        "migration {version} of the database {problem}; this release cannot run on it: restore \
         the backup taken before the upgrade. Nothing was changed"
    )]
    MigrationMismatch {
        /// The migration's version.
        version: i64,
        /// What is wrong with it.
        problem: &'static str,
    },

    /// The configured data directory does not exist.
    #[error(
        "data directory {} does not exist; run `gono-cloud init` or fix storage.data_dir",
        path.display()
    )]
    DataDirMissing {
        /// Configured data directory.
        path: PathBuf,
    },

    /// Two directories that must share a file system (for atomic renames) do not.
    #[error(
        "{} and {} are on different file systems; uploads are moved into place with an \
         atomic rename, so the whole data directory must be on one file system",
        first.display(),
        second.display()
    )]
    CrossDevice {
        /// First directory.
        first: PathBuf,
        /// Directory on a different file system.
        second: PathBuf,
    },

    /// A new account's directory already holds files, probably of a deleted account with the
    /// same id.
    #[error(
        "{} already exists and is not empty; it may belong to a deleted account with the same \
         id. Move it away and try again",
        path.display()
    )]
    UserDirNotEmpty {
        /// The non-empty directory.
        path: PathBuf,
    },

    /// A file system operation failed.
    #[error("I/O error on {}", path.display())]
    Io {
        /// Path the operation was acting on.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },

    /// A username does not satisfy [`Username`]'s rules.
    #[error("invalid username {username:?}: {reason}")]
    InvalidUsername {
        /// The rejected input.
        username: String,
        /// Which rule was violated.
        reason: &'static str,
    },

    /// A display name is empty, too long or contains control characters.
    #[error("invalid display name: {0}")]
    InvalidDisplayName(&'static str),

    /// A permission string is neither `view` nor `full`.
    #[error("invalid permission {0:?}: expected `view` or `full`")]
    InvalidPermission(String),

    /// A new web login password does not satisfy the password policy.
    ///
    /// The message never contains the password itself.
    #[error("invalid password: {0}")]
    InvalidPassword(&'static str),

    /// Hashing a password failed. The password itself is never part of the error.
    #[error("password hashing failed")]
    PasswordHash(#[source] argon2::password_hash::Error),

    /// A user with this name already exists.
    #[error("user {0} already exists")]
    UserExists(Username),

    /// The name belonged to a deleted account that registered devices for remote access, whose
    /// statements name it; it is never given to another account (protocol 9.1).
    #[error(
        "the name {0} belonged to a deleted account that used remote access and cannot be used again"
    )]
    UsernameRetired(Username),

    /// No account has this name.
    #[error("user {0} does not exist")]
    UserNotFound(Username),

    /// An app password label is empty, too long or contains control characters.
    #[error("invalid label: {0}")]
    InvalidLabel(&'static str),

    /// The mounts of an app password are inconsistent.
    #[error("invalid scopes: {0}")]
    InvalidScopes(String),

    /// Two-step verification is enrolled already.
    #[error("two-step verification is on already")]
    TwoFactorEnrolled,

    /// A field of a device (name, product, platform, services) is not acceptable.
    #[error("invalid device {field}: {reason}")]
    InvalidDevice {
        /// Which field.
        field: &'static str,
        /// Which rule was violated.
        reason: &'static str,
    },

    /// A storage path is not acceptable.
    #[error("invalid path {path:?}: {source}")]
    InvalidPath {
        /// The rejected input.
        path: String,
        /// Which rule was violated.
        #[source]
        source: crate::path::PathError,
    },

    /// The change would leave no enabled admin account, so nobody could use the web admin UI.
    #[error("{0} is the last enabled admin; make another account an admin first, or keep this one")]
    LastAdmin(Username),

    /// `init` was run against a database that already has accounts.
    #[error("the database already contains users; manage accounts with `gono-cloud user`")]
    AlreadyInitialized,

    /// A bucket name breaks the naming rules.
    #[error("invalid bucket name {name:?}: {reason}")]
    InvalidBucketName {
        /// The rejected name.
        name: String,
        /// Which rule it breaks.
        reason: &'static str,
    },

    /// The bucket name is taken.
    #[error("bucket {name} exists already{}", if *.yours { " and is yours" } else { "" })]
    BucketExists {
        /// The name.
        name: String,
        /// The bucket belongs to the account that asked for it.
        yours: bool,
    },

    /// A folder cannot be bound as a bucket.
    #[error("cannot bind {path}: {reason}")]
    InvalidBucketFolder {
        /// The folder.
        path: String,
        /// Why not.
        reason: &'static str,
    },

    /// Not a bucket's anonymous access mode.
    #[error("invalid anonymous access {0:?}: expected private, acl or public-read")]
    InvalidAnonymous(String),

    /// The grants of an S3 access key are inconsistent.
    #[error("invalid S3 key grants: {0}")]
    InvalidGrants(String),

    /// A value stored as JSON (a bucket's CORS rules, tags, lifecycle rules or website
    /// configuration) is not JSON.
    #[error("the {0} of a bucket must be JSON")]
    InvalidJson(&'static str),

    /// An entitlement cannot be granted or changed as asked: a product the server does not
    /// know, or seats out of range.
    #[error("invalid entitlement: {0}")]
    InvalidEntitlement(&'static str),

    /// An order cannot be placed or settled as asked: a product the server does not know, a
    /// malformed channel, amount or currency.
    #[error("invalid order: {0}")]
    InvalidOrder(&'static str),

    /// A batch of activation codes cannot be made as asked: a malformed or taken name, a product
    /// codes do not grant, or a size out of range.
    #[error("invalid batch: {0}")]
    InvalidBatch(&'static str),

    /// An organization cannot change as asked: it does not exist, or its holder cannot be made.
    #[error("invalid organization: {0}")]
    InvalidOrganization(&'static str),

    /// The account pays for an organization: an admin changes its payer, or its payer hands it
    /// over or dissolves it, before the account can be deleted (D19).
    #[error("{0} pays for the organization {1:?}: change its payer or dissolve it first")]
    PaysForOrganization(Username, String),

    /// The account is an organization's holder, which goes only when the organization is
    /// dissolved.
    #[error("{0} holds what the organization {1:?} buys: dissolve the organization instead")]
    OrganizationHolder(Username, String),

    /// Coupons cannot be made as asked: a malformed or taken batch name, a product not on
    /// sale, or terms out of range.
    #[error("invalid coupon: {0}")]
    InvalidCoupon(&'static str),

    /// A product's plugin failed in a hook the operation needed (a trap, a timeout, too many
    /// calls at once), or answered what the engine cannot take: nothing changed.
    #[error("{0}")]
    Plugin(String),
}

/// Errors raised while loading or validating the configuration file.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("failed to read config file {}", path.display())]
    Read {
        /// Path of the config file.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },

    /// The file is not valid TOML or does not match the schema (unknown keys, wrong types).
    #[error("failed to parse config file {}", path.display())]
    Parse {
        /// Path of the config file.
        path: PathBuf,
        /// Parser error, including the line and column of the problem.
        #[source]
        source: Box<toml::de::Error>,
    },

    /// The file parsed, but one or more values are not acceptable.
    #[error("invalid configuration:{}", DisplayIssues(.0))]
    Invalid(Vec<ValidationIssue>),
}

/// One rejected configuration value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    /// Dotted key of the offending value, for example `server.bind`.
    pub key: &'static str,
    /// What is wrong and, where possible, how to fix it.
    pub message: String,
}

impl fmt::Display for ValidationIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

/// Renders every issue on its own line so operators can fix them all in one pass.
struct DisplayIssues<'a>(&'a [ValidationIssue]);

impl fmt::Display for DisplayIssues<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for issue in self.0 {
            write!(f, "\n  - {issue}")?;
        }
        Ok(())
    }
}
