//! The account API (`docs/account-api.md`): what a registered device asks of its account.
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /gono/v1/account` | The account as the device's product sees it: entitlement, seats, the product's devices, this device's token. |
//! | `POST /gono/v1/licence` | A licence token for the device: `200`, `403 not_entitled`, `409 too_many_devices` with the devices, `404 not_offered` without `[licence]`. |
//! | `DELETE /gono/v1/devices/<endpoint id>` | Signs out another device of the account and licence-only product, freeing its seat. |
//! | `POST /gono/v1/codes/redeem` | Redeems an activation code for the account ([`crate::codes`]). |
//!
//! Every call authenticates as `DELETE /gono/v1/device` does: HTTP Basic with the account's
//! username and the device's app password, failures counted by the shared limiter. The routes
//! exist with the account service ([`AppState::connect`]); licences need `[licence]` as well
//! ([`AppState::licences`]). A call records the device as seen, so the lists show when a
//! licence-only device last asked.

use std::{
    net::{IpAddr, SocketAddr},
    path::Path,
};

use anyhow::Context as _;
use axum::{
    extract::{ConnectInfo, Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use gono_protocol::{
    account::{
        AccountInfo, Entitlement, IssuedLicence, ProductDevice, Seats, Storage, TooManyDevices,
        errors,
    },
    connect::DeviceId,
};
use gono_server_core::{
    audit::Actor,
    config::Config,
    db,
    devices::{self, Device, EndpointId},
    entitlements::{self, Issued, LicenceSettings, ProductView},
    licence::LicenceKey,
};

use crate::{
    app::AppState,
    connect::{connect_of, device_login, json},
};

/// The server's licence key and how it issues licences (`[licence]`).
#[derive(Debug)]
pub struct Licences {
    /// The key tokens are signed with.
    pub key: LicenceKey,
    /// Issuer, lifetime, renewal and grace.
    pub settings: LicenceSettings,
}

impl Licences {
    /// The licences of `config` for the server origin `issuer`: `None` without `[licence]`.
    /// A configured key file that is missing or unreadable stops the start: products trust
    /// the key by its ID, so the server must not run on without it, nor make another.
    pub fn from_config(config: &Config, issuer: &str) -> anyhow::Result<Option<Self>> {
        let Some(licence) = &config.licence else {
            return Ok(None);
        };
        let path: &Path = &licence.key_file;
        let key = LicenceKey::load(path, &licence.key_id)
            .with_context(|| format!("read licence.key_file {}", path.display()))?
            .with_context(|| {
                format!(
                    "licence.key_file {} does not exist: make it with `gono-cloud licence \
                     keygen`, or restore it from its backup",
                    path.display()
                )
            })?;
        Ok(Some(Self {
            key,
            settings: LicenceSettings::new(issuer, licence),
        }))
    }
}

/// The JSON answer of `code` with `status`.
fn error(status: u16, code: &str) -> Response {
    json(status, &serde_json::json!({ "error": code }))
}

/// The answer to a database failure.
pub(crate) fn unavailable(err: &gono_server_core::Error, what: &str) -> Response {
    tracing::error!(error = %err, "account API: cannot {what}");
    StatusCode::SERVICE_UNAVAILABLE.into_response()
}

/// The device of an authenticated request, recorded as seen, with its client address.
pub(crate) async fn caller(
    state: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
) -> Result<(Device, String, String, IpAddr), Box<Response>> {
    let connect = connect_of(state)?;
    let login = device_login(state, &connect, peer, headers).await?;
    // Best effort: the lists show when a device last asked.
    if let Err(err) = devices::record_seen(&state.db, login.device.id, db::unix_now()).await {
        tracing::warn!(error = %err, "cannot record a device as seen");
    }
    Ok((
        login.device,
        login.username,
        login.display_name,
        login.client_ip,
    ))
}

/// The wire form of a device of the product list.
pub fn product_device(entry: &entitlements::ProductDevice, this: Option<i64>) -> ProductDevice {
    let device = &entry.device;
    ProductDevice {
        // Registered keys are valid; a key that is not would be listed as all zeros.
        endpoint_id: wire_id(device.endpoint_id),
        name: device.name.clone(),
        platform: device.platform.clone(),
        version: device.version.clone(),
        registered_at: device.registered_at,
        last_seen_at: device.last_seen_at,
        licensed_until: entry.licensed_until,
        this_device: this == Some(device.id),
    }
}

/// The wire form of a device key.
fn wire_id(key: EndpointId) -> DeviceId {
    DeviceId::from_bytes(&key.0)
        .or_else(|_| DeviceId::from_bytes(&[0; 32]))
        .unwrap_or_else(|_| unreachable!("all zeros is a valid encoding"))
}

/// The seats of a view.
pub fn seats(view: &ProductView) -> Seats {
    let extra = view
        .entitlement
        .as_ref()
        .map_or(0, |entitlement| entitlement.extra_seats);
    Seats {
        taken: u32::try_from(view.seats_taken).unwrap_or(u32::MAX),
        limit: u32::try_from(view.seats_limit).unwrap_or(u32::MAX),
        extra: u32::try_from(extra).unwrap_or(0),
        extra_until: view
            .entitlement
            .as_ref()
            .filter(|_| extra > 0)
            .and_then(|entitlement| entitlement.extra_seats_until),
    }
}

/// The wire form of an entitlement, active by `grace` at `now`.
pub fn entitlement(entitlement: &entitlements::Entitlement, grace: i64, now: i64) -> Entitlement {
    Entitlement {
        plan: entitlement.plan.clone(),
        tier: entitlement.tier.clone(),
        paid_until: entitlement.paid_until,
        active: entitlement.is_active(now, grace),
        tier_until: Some(entitlement.tier_until),
        next_tier: entitlement.next_tier.clone(),
        trial: entitlement.trial,
        perpetual: entitlement.perpetual,
        updates_until: entitlement.updates_until,
        services: entitlement
            .services
            .enabled()
            .map(|service| service.as_str().to_owned())
            .collect(),
        organization: None,
    }
}

/// The grace period of the server's licences: none without `[licence]`.
pub fn grace(state: &AppState) -> i64 {
    state
        .licences
        .as_ref()
        .map_or(0, |licences| licences.settings.grace)
}

/// `GET /gono/v1/account`.
pub async fn account(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let (device, username, display_name, _) = match caller(&state, peer, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let now = db::unix_now();
    let view = match entitlements::product_view(
        &state.db,
        &state.products,
        device.user_id,
        &device.product,
        now,
    )
    .await
    {
        Ok(view) => view,
        Err(err) => return unavailable(&err, "read the account's product"),
    };
    let current = match entitlements::current(&state.db, device.id, &device.product, now).await {
        Ok(current) => current,
        Err(err) => return unavailable(&err, "read a device's licence"),
    };
    let renew_after = state
        .licences
        .as_ref()
        .map_or(0, |licences| licences.settings.renew_after);
    let storage = match crate::files::account::storage::status(&state, device.user_id, now).await {
        Ok(status) => Storage {
            used: status.usage.total(),
            uploads: status.usage.uploads,
            quota: status.limit.bytes,
            read_only: status.read_only(),
            grace_ends_at: status.grace.map(|grace| grace.ends_at),
        },
        Err(err) => return unavailable(&err, "read the account's storage"),
    };
    let info = AccountInfo {
        username,
        display_name,
        product: device.product.clone(),
        entitlement: view.entitlement.as_ref().map(|e| Entitlement {
            organization: view.organization.clone(),
            ..entitlement(e, grace(&state), now)
        }),
        seats: seats(&view),
        devices: view
            .devices
            .iter()
            .map(|entry| product_device(entry, Some(device.id)))
            .collect(),
        licence: current.map(|licence| IssuedLicence {
            renew_after: licence
                .issued_at
                .saturating_add(renew_after)
                .min(licence.expires_at),
            token: licence.token,
            expires_at: licence.expires_at,
        }),
        licences_offered: state.licences.is_some(),
        storage: Some(storage),
    };
    json(200, &serde_json::to_value(info).unwrap_or_default())
}

/// `POST /gono/v1/licence`.
pub async fn licence(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let (device, username, _, client_ip) = match caller(&state, peer, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let Some(licences) = state.licences.clone() else {
        return error(404, errors::NOT_OFFERED);
    };
    let now = db::unix_now();
    match entitlements::issue(
        &state.db,
        &state.products,
        &licences.key,
        &licences.settings,
        &device,
        Some(client_ip),
        now,
    )
    .await
    {
        Ok(Issued::Licence {
            licence,
            renew_after,
        }) => {
            tracing::debug!(user = %username, device = %device.endpoint_id.short(), "licence issued");
            let issued = IssuedLicence {
                token: licence.token,
                expires_at: licence.expires_at,
                renew_after,
            };
            json(200, &serde_json::to_value(issued).unwrap_or_default())
        }
        Ok(Issued::NotEntitled) => error(403, errors::NOT_ENTITLED),
        Ok(Issued::TooManyDevices(view)) => {
            let refusal = TooManyDevices {
                error: errors::TOO_MANY_DEVICES.to_owned(),
                seats: seats(&view),
                devices: view
                    .devices
                    .iter()
                    .map(|entry| product_device(entry, Some(device.id)))
                    .collect(),
            };
            json(409, &serde_json::to_value(refusal).unwrap_or_default())
        }
        Err(err) => unavailable(&err, "issue a licence"),
    }
}

/// `DELETE /gono/v1/devices/<endpoint id>`: signs out a registered device of the caller's
/// account and product, which must be licence-only (devices of remote products revoke each
/// other over the control channel). `404 not_found` for anything else, the caller's own
/// device included (it signs itself out with `DELETE /gono/v1/device`).
pub async fn remove_device(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    UrlPath(hex): UrlPath<String>,
) -> Response {
    let (device, username, _, _) = match caller(&state, peer, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let not_found = || error(404, errors::NOT_FOUND);
    let Some(key) = EndpointId::parse(&hex) else {
        return not_found();
    };
    let target = match devices::find(&state.db, key).await {
        Ok(Some(target))
            if target.user_id == device.user_id
                && target.product == device.product
                && !state.products.is_remote(&target.product)
                && target.is_active()
                && target.id != device.id =>
        {
            target
        }
        Ok(_) => return not_found(),
        Err(err) => return unavailable(&err, "find a device"),
    };
    let Ok(connect) = connect_of(&state) else {
        return not_found();
    };
    match connect.sign_out(&target, Actor::Device).await {
        Ok(_) => {
            tracing::info!(
                user = %username,
                device = %target.endpoint_id.short(),
                by = %device.endpoint_id.short(),
                "device removed by another device of its account"
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => unavailable(&err, "sign a device out"),
    }
}
