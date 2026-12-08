//! The services of an account as the pages show them (`gono_server_core::services`): their
//! names and descriptions in the page's language, whether this server offers them at all,
//! whether the account has them, and which entitlement grants them
//! (`gono_server_core::service_grants`).

use gono_server_core::{
    products::Products,
    service_grants::ServiceGrant,
    services::{Service, Services},
};

use crate::{
    app::AppState,
    i18n::{Lang, Text, fill},
};

/// One service of one account, for a page.
#[derive(Debug, Clone)]
pub struct ServiceRow {
    /// The service's name in forms and URLs (`files`, `webdav`, ...).
    pub id: &'static str,
    /// Its name in the page's language.
    pub name: &'static str,
    /// What it allows, in the page's language.
    pub note: &'static str,
    /// The account has it.
    pub on: bool,
    /// This server offers it: the feature behind it is configured (the web file UI, the S3 API,
    /// remote connectivity). WebDAV is always offered.
    pub offered: bool,
    /// What grants it besides the switch, in words ([`granted`]).
    pub granted: Option<String>,
}

/// The name of `service` in the language of `t`.
pub fn name(t: &Text, service: Service) -> &'static str {
    match service {
        Service::Files => t.svc_files,
        Service::Webdav => t.svc_webdav,
        Service::S3 => t.svc_s3,
        Service::Direct => t.svc_direct,
        Service::Relay => t.svc_relay,
    }
}

/// What `service` allows, in the language of `t`.
pub fn note(t: &Text, service: Service) -> &'static str {
    match service {
        Service::Files => t.svc_files_note,
        Service::Webdav => t.svc_webdav_note,
        Service::S3 => t.svc_s3_note,
        Service::Direct => t.svc_direct_note,
        Service::Relay => t.svc_relay_note,
    }
}

/// Whether this server offers `service`: an account that has it can use it only then.
pub fn offered(state: &AppState, service: Service) -> bool {
    match service {
        Service::Files => state.files.is_some(),
        Service::Webdav => true,
        Service::S3 => state.s3.is_some(),
        Service::Direct | Service::Relay => state.remote().is_some(),
    }
}

/// Every service, with whether `services` (an account's switches) has it, whether this server
/// offers it and what of `grants` grants it; `date` writes the end of a grant.
pub fn rows(
    t: &Text,
    state: &AppState,
    services: Services,
    grants: &[ServiceGrant],
    date: impl Fn(i64) -> String,
) -> Vec<ServiceRow> {
    Service::ALL
        .into_iter()
        .map(|service| ServiceRow {
            id: service.as_str(),
            name: name(t, service),
            note: note(t, service),
            on: services.has(service),
            offered: offered(state, service),
            granted: granted(t, &state.products, grants, service, &date),
        })
        .collect()
}

/// What grants `service` among `grants` (an account's), in words: "Through Example Drive
/// (Pro) until …", by the grant that lasts longest, with the organization of a seat's grant:
/// "Through Example Drive (Pro, Acme) until …"; `None` when none does.
pub fn granted(
    t: &Text,
    products: &Products,
    grants: &[ServiceGrant],
    service: Service,
    date: impl Fn(i64) -> String,
) -> Option<String> {
    let grant = grants
        .iter()
        .filter(|grant| grant.service == service)
        .max_by_key(|grant| grant.ends_at)?;
    let chinese = t.lang() == Lang::Zh;
    let product = products.find(&grant.product);
    let name = products.name(&grant.product, chinese);
    let mut notes = Vec::new();
    if product.is_some_and(|product| product.tiers.len() > 1) {
        notes.push(grant.tier.clone());
    }
    if let Some(organization) = &grant.organization {
        notes.push(organization.clone());
    }
    let by = match notes.is_empty() {
        true => name,
        false => format!("{name} ({})", notes.join(", ")),
    };
    Some(fill(t.svc_granted, &[&by, &date(grant.ends_at)]))
}

/// The names of the services `services` has, separated by commas, or "None".
pub fn summary(t: &Text, services: Services) -> String {
    if services.is_none() {
        return t.svc_none.to_owned();
    }
    services
        .enabled()
        .map(|service| name(t, service))
        .collect::<Vec<_>>()
        .join(", ")
}
