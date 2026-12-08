//! The services an account may use.
//!
//! Every account has five switches, all off until an admin turns them on (the web admin UI or
//! `gono-cloud user services`); a new account, the first admin included, can only sign in to
//! the web pages, change its password and display name and set up two-step verification. Each
//! request path checks the switch of its service next to the account's `enabled` flag:
//!
//! - [`Service::Files`]: the web file UI (`/apps/files/`).
//! - [`Service::Webdav`]: everything Nextcloud clients use: WebDAV, chunked uploads, OCS,
//!   notify_push, direct links and the Login Flow v2 grants of app passwords.
//! - [`Service::S3`]: the S3 API with the account's access keys, and anonymous reads of its
//!   buckets.
//! - [`Service::Direct`]: remote access for devices ("direct connections"): registering them,
//!   the directory, connection requests and addresses, pairing, and the relay at the limited
//!   rate, enough for handshakes and for finding a direct path.
//! - [`Service::Relay`]: the relay at the full rate. It needs [`Service::Direct`]: turning it
//!   on turns that on as well ([`Services::normalized`]), and the schema refuses a row with
//!   relay but not direct connections.
//!
//! The switches are columns of `users` (`service_files`, ...). [`Services`] reads them with
//! `#[sqlx(flatten)]` from the columns of [`COLUMNS`] (or [`USER_COLUMNS`] for a query that
//! joins `users` as `u`).
//!
//! **Effective services.** An account may use a service when its switch is on **or** it is
//! granted: an entitlement grants the services of the tier whose period runs (template T3,
//! [`crate::service_grants`], [`entitlement_grant!`]), its own or, through a seat, its
//! organization's ([`seat_grant!`], [`crate::organizations`]), and metered usage grants each
//! metered product's services while the account's credits or postpaid terms of that product pay
//! for them, or its postpaid organization's ([`metering_grant!`], [`billed_to!`]); an overdue
//! bill of a product, the account's or its organization's, takes that product's metered grant
//! away again ([`overdue_bill!`]), never what an entitlement or another product grants (D15).
//! Every check reads that one SQL expression, [`effective!`] (and [`EFFECTIVE_USER_COLUMNS`],
//! [`Service::effective_sql`]): the request paths, the relay's directory and the quota review.
//! The admin UI and the CLI show and change the switches; they show the grants beside them.

use std::{fmt, str::FromStr};

use sqlx::FromRow;

use crate::db::Flag;

/// One of the five services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Service {
    /// The web file UI.
    Files,
    /// WebDAV and the rest of the Nextcloud protocol surface.
    Webdav,
    /// The S3 API.
    S3,
    /// Remote access for devices, with the relay at the limited rate.
    Direct,
    /// The relay at the full rate.
    Relay,
}

impl Service {
    /// Every service, in the order they are shown.
    pub const ALL: [Self; 5] = [
        Self::Files,
        Self::Webdav,
        Self::S3,
        Self::Direct,
        Self::Relay,
    ];

    /// The name used in the CLI, URLs and the protocol: `files`, `webdav`, `s3`, `direct`,
    /// `relay`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Webdav => "webdav",
            Self::S3 => "s3",
            Self::Direct => "direct",
            Self::Relay => "relay",
        }
    }
}

impl Service {
    /// Its column in `users`: `service_files`, `service_webdav`, ...
    pub const fn column(self) -> &'static str {
        match self {
            Self::Files => "service_files",
            Self::Webdav => "service_webdav",
            Self::S3 => "service_s3",
            Self::Direct => "service_direct",
            Self::Relay => "service_relay",
        }
    }

    /// SQL, for a query that joins `users` as `u`: whether the account may use the service
    /// now ([`effective!`]).
    pub const fn effective_sql(self) -> &'static str {
        match self {
            Self::Files => crate::services::effective!("files"),
            Self::Webdav => crate::services::effective!("webdav"),
            Self::S3 => crate::services::effective!("s3"),
            Self::Direct => crate::services::effective!("direct"),
            Self::Relay => crate::services::effective!("relay"),
        }
    }

    /// The service's name in English messages: "web files", "WebDAV", "S3", "direct
    /// connections", "relay".
    pub const fn label(self) -> &'static str {
        match self {
            Self::Files => "web files",
            Self::Webdav => "WebDAV",
            Self::S3 => "S3",
            Self::Direct => "direct connections",
            Self::Relay => "relay",
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Service {
    type Err = UnknownService;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|service| service.as_str() == value)
            .ok_or_else(|| UnknownService(value.to_owned()))
    }
}

/// A name that is not one of [`Service::ALL`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown service {0:?}; the services are files, webdav, s3, direct and relay")]
pub struct UnknownService(pub String);

/// The switches of one account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, FromRow)]
pub struct Services {
    /// [`Service::Files`].
    #[sqlx(rename = "service_files", try_from = "Flag")]
    pub files: bool,
    /// [`Service::Webdav`].
    #[sqlx(rename = "service_webdav", try_from = "Flag")]
    pub webdav: bool,
    /// [`Service::S3`].
    #[sqlx(rename = "service_s3", try_from = "Flag")]
    pub s3: bool,
    /// [`Service::Direct`].
    #[sqlx(rename = "service_direct", try_from = "Flag")]
    pub direct: bool,
    /// [`Service::Relay`].
    #[sqlx(rename = "service_relay", try_from = "Flag")]
    pub relay: bool,
}

/// The service columns of `users`, for a query on `users` itself.
pub const COLUMNS: &str =
    "service_files, service_webdav, service_s3, service_direct, service_relay";

/// The service columns of `users` joined as `u`.
pub const USER_COLUMNS: &str =
    "u.service_files, u.service_webdav, u.service_s3, u.service_direct, u.service_relay";

/// SQL, for a query that joins `users` as `u`: whether an entitlement grants account `u` the
/// service `$service` (`"files"`, `"webdav"`, `"s3"`, `"direct"` or `"relay"`) now, through the
/// services of the tier whose period runs (template T3, [`crate::service_grants`]): its own, or
/// that of an organization whose seat of the product it holds ([`seat_grant!`]).
macro_rules! entitlement_grant {
    ($service:literal) => {
        concat!(
            "(EXISTS (SELECT 1 FROM service_grants sg WHERE sg.user_id = u.id AND sg.service = '",
            $service,
            "') OR ",
            crate::services::seat_grant!($service),
            ")"
        )
    };
}
pub(crate) use entitlement_grant;

/// SQL, for a query that joins `users` as `u`: whether a seat of an organization's entitlement
/// grants account `u` the service `$service` now ([`crate::organizations`]): the organization's
/// holder has the grant (`service_grants`) of a product whose seat `u` holds.
macro_rules! seat_grant {
    ($service:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM organization_seats sts \
             JOIN organizations sto ON sto.id = sts.org_id \
             JOIN service_grants stg ON stg.user_id = sto.holder_id AND stg.product = sts.product \
             WHERE sts.user_id = u.id AND stg.service = '",
            $service,
            "')"
        )
    };
}
pub(crate) use seat_grant;

/// SQL, for a query that joins `users` as `u`: the id of the account whose billing account of
/// the product `$product` (an SQL expression, such as a column) pays for the metered usage of
/// `u`: the holder of its organization while that organization pays the product afterwards (its
/// members' usage goes on its bills, [`crate::organizations`]), else `u` itself.
macro_rules! billed_to {
    ($product:literal) => {
        concat!(
            "COALESCE((SELECT bto.holder_id FROM organization_members btm \
             JOIN organizations bto ON bto.id = btm.org_id \
             JOIN billing_accounts btb ON btb.user_id = bto.holder_id \
             WHERE btb.product = ",
            $product,
            " AND btm.user_id = u.id AND btb.postpaid = 1), u.id)"
        )
    };
}
pub(crate) use billed_to;

/// SQL, for a query that joins `users` as `u`: whether metered usage of the product `$product`
/// (an SQL expression) pays for account `u` now ([`crate::credits`]): the billing account of the
/// product that pays for it ([`billed_to!`], its own or its postpaid organization's) is not
/// limited (its credits ran out, its cap is reached or a bill is overdue) and is postpaid or
/// holds credits.
macro_rules! metering_funded {
    ($product:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM billing_accounts mf WHERE mf.product = ",
            $product,
            " AND mf.user_id = ",
            crate::services::billed_to!($product),
            " AND mf.limited_since IS NULL AND (mf.postpaid = 1 OR mf.balance > 0))"
        )
    };
}
pub(crate) use metering_funded;

/// SQL, for a query that joins `users` as `u`: whether account `u`, or the organization it
/// belongs to, has an overdue bill of the product `$product` (an SQL expression) (D15), which
/// takes what that product's metered usage grants down to its free tier. What an entitlement
/// grants, another product's metered grant and an admin's switch stay (design 6.2: files
/// already stored and licences are untouched).
macro_rules! overdue_bill {
    ($product:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM billing_accounts ob WHERE ob.product = ",
            $product,
            " AND ob.limited_reason = 'overdue' \
             AND (ob.user_id = u.id OR ob.user_id IN (SELECT obo.holder_id \
             FROM organization_members obm JOIN organizations obo ON obo.id = obm.org_id \
             WHERE obm.user_id = u.id)))"
        )
    };
}
pub(crate) use overdue_bill;

/// SQL, for a query that joins `users` as `u`: whether metered usage grants account `u` the
/// service `$service` (`"files"`, `"webdav"`, `"s3"`, `"direct"` or `"relay"`) now: the
/// services of a product with meters (`[products.<slug>] services`, kept in `metered_services`
/// by [`crate::metering::keep_services`]) while [`metering_funded!`] for that product and no
/// bill of it is overdue ([`overdue_bill!`]). Direct connections, with the relay at the limited
/// rate, are the free tier: unmetered, they stay with every account that has a billing account
/// of a product that grants them.
macro_rules! metering_grant {
    ("direct") => {
        concat!(
            "EXISTS (SELECT 1 FROM metered_services ms JOIN billing_accounts mg \
             ON mg.product = ms.product WHERE ms.service = 'direct' AND mg.user_id = ",
            crate::services::billed_to!("ms.product"),
            ")"
        )
    };
    ($service:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM metered_services ms WHERE ms.service = '",
            $service,
            "' AND ",
            crate::services::metering_funded!("ms.product"),
            " AND NOT ",
            crate::services::overdue_bill!("ms.product"),
            ")"
        )
    };
}
pub(crate) use metering_grant;

/// SQL, for a query that joins `users` as `u`: whether account `u` may use the service
/// `$service` now. This is the one place every service check reads: the account's own switch
/// (an admin's, which nothing overrides), what an entitlement grants ([`entitlement_grant!`]),
/// or what a product's metered usage grants unless a bill of that product is overdue
/// ([`metering_grant!`], [`overdue_bill!`]). An overdue bill downgrades the services of its
/// product's metering only (D15, design 6.2): direct connections, with the relay at the limited
/// rate, are the free tier it falls back to, and entitlements keep what they grant.
macro_rules! effective {
    // A forwarded literal no longer matches `"direct"`, so direct connections have their own arm.
    ("direct") => {
        concat!(
            "(u.service_direct = 1 OR ",
            crate::services::entitlement_grant!("direct"),
            " OR ",
            crate::services::metering_grant!("direct"),
            ")"
        )
    };
    ($service:literal) => {
        concat!(
            "(u.service_",
            $service,
            " = 1 OR ",
            crate::services::entitlement_grant!($service),
            " OR ",
            crate::services::metering_grant!($service),
            ")"
        )
    };
}
pub(crate) use effective;

/// SQL, for a query that joins `users` as `u`: the services account `u` may use now
/// ([`effective!`]), named as the columns of [`USER_COLUMNS`], so that [`Services`] reads them.
/// Requests check these; the admin UI shows and changes the switches themselves
/// ([`USER_COLUMNS`]).
macro_rules! effective_user_columns {
    () => {
        concat!(
            crate::services::effective!("files"),
            " AS service_files, ",
            crate::services::effective!("webdav"),
            " AS service_webdav, ",
            crate::services::effective!("s3"),
            " AS service_s3, ",
            crate::services::effective!("direct"),
            " AS service_direct, ",
            crate::services::effective!("relay"),
            " AS service_relay"
        )
    };
}
pub(crate) use effective_user_columns;

/// [`effective_user_columns!`] as a constant.
pub const EFFECTIVE_USER_COLUMNS: &str = effective_user_columns!();

impl Services {
    /// No service: the state of every new account.
    pub const NONE: Self = Self {
        files: false,
        webdav: false,
        s3: false,
        direct: false,
        relay: false,
    };

    /// Every service.
    pub const ALL: Self = Self {
        files: true,
        webdav: true,
        s3: true,
        direct: true,
        relay: true,
    };

    /// Whether `service` is on.
    pub const fn has(self, service: Service) -> bool {
        match service {
            Service::Files => self.files,
            Service::Webdav => self.webdav,
            Service::S3 => self.s3,
            Service::Direct => self.direct,
            Service::Relay => self.relay,
        }
    }

    /// These switches with `service` set to `on`, normalized.
    #[must_use]
    pub const fn with(mut self, service: Service, on: bool) -> Self {
        match service {
            Service::Files => self.files = on,
            Service::Webdav => self.webdav = on,
            Service::S3 => self.s3 = on,
            Service::Direct => {
                self.direct = on;
                // Without direct connections there is no full-rate relay either.
                if !on {
                    self.relay = false;
                }
            }
            Service::Relay => self.relay = on,
        }
        self.normalized()
    }

    /// The switches as stored: the relay needs direct connections, so relay turns them on.
    #[must_use]
    pub const fn normalized(mut self) -> Self {
        if self.relay {
            self.direct = true;
        }
        self
    }

    /// The services that are on, in the order of [`Service::ALL`].
    pub fn enabled(self) -> impl Iterator<Item = Service> {
        Service::ALL
            .into_iter()
            .filter(move |service| self.has(*service))
    }

    /// Whether no service is on.
    pub fn is_none(self) -> bool {
        self.enabled().next().is_none()
    }
}

impl fmt::Display for Services {
    /// The services that are on, separated by commas (`webdav,s3`), or `none`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_none() {
            return f.write_str("none");
        }
        for (index, service) in self.enabled().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }
            f.write_str(service.as_str())?;
        }
        Ok(())
    }
}

/// Parses a comma-separated list of service names (`webdav,s3`); `all` names every service and
/// `none` (or an empty list) none.
pub fn parse_list(value: &str) -> Result<Vec<Service>, UnknownService> {
    let mut services = Vec::new();
    for name in value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        match name {
            "all" => services.extend(Service::ALL),
            "none" => {}
            _ => services.push(name.parse()?),
        }
    }
    services.sort_unstable();
    services.dedup();
    Ok(services)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for service in Service::ALL {
            assert_eq!(service.as_str().parse::<Service>().unwrap(), service);
        }
        assert!("ftp".parse::<Service>().is_err());
    }

    #[test]
    fn the_relay_needs_direct_connections() {
        let relay = Services::NONE.with(Service::Relay, true);
        assert!(relay.relay && relay.direct);
        let off = relay.with(Service::Direct, false);
        assert!(!off.relay && !off.direct);
        // Turning the relay off keeps direct connections.
        let direct = relay.with(Service::Relay, false);
        assert!(direct.direct && !direct.relay);
    }

    #[test]
    fn lists_parse_and_print() {
        assert_eq!(
            parse_list("s3, webdav,s3").unwrap(),
            [Service::Webdav, Service::S3]
        );
        assert_eq!(parse_list("all").unwrap(), Service::ALL);
        assert!(parse_list("none").unwrap().is_empty());
        assert!(parse_list("webdav,ftp").is_err());
        assert_eq!(Services::NONE.to_string(), "none");
        assert_eq!(
            Services::NONE
                .with(Service::Webdav, true)
                .with(Service::Relay, true)
                .to_string(),
            "webdav,direct,relay"
        );
    }
}
