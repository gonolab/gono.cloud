//! Redeeming activation codes ([`gono_server_core::codes`]) for an account.
//!
//! | Request | Answer |
//! |---|---|
//! | `POST /gono/v1/codes/redeem` `{code}` | A registered device redeems a code for its account (`docs/account-api.md`): `200` with the product, the plan and the entitlement afterwards; `404 code_invalid`, `409 code_used`, `429 rate_limited` with `Retry-After`. |
//!
//! The account page ([`crate::files::account`]) and the mini program ([`crate::wechat`]) redeem
//! through [`redeem`] as well, so that the three share one limit: failed attempts count against
//! the account ([`ACCOUNT_POLICY`]) and against the client's address ([`ADDRESS_POLICY`]), and
//! while either has none left, nothing is tried. Codes have 100 random bits, so guessing one is
//! hopeless anyway; the limit keeps the attempts and the database's work bounded. A repeated
//! request for a code the account has redeemed already does not count: its first answer may
//! have been lost.

use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use gono_protocol::account::{CodeUsed, RedeemCode, RedeemedCode, errors};
use gono_server_core::{
    audit::Actor,
    codes::{self, Code, Redeemed},
    db,
    entitlements::Entitlement,
};

use crate::{
    account_api,
    app::AppState,
    connect::json,
    ratelimit::{Policy, RateLimiter},
};

/// Failed redemptions an account may make: 10 at once, then one more every 5 minutes.
pub const ACCOUNT_POLICY: Policy = Policy {
    burst: 10,
    refill: Duration::from_secs(5 * 60),
};

/// Failed redemptions from one address (an IPv6 /64): 30 at once, then one more a minute. More
/// than an account's, since many people may share an address behind a carrier's NAT.
pub const ADDRESS_POLICY: Policy = Policy {
    burst: 30,
    refill: Duration::from_secs(60),
};

/// The most bytes of a request to `POST /gono/v1/codes/redeem`.
const MAX_BODY_BYTES: usize = 4 * 1024;

/// The failed redemptions of each account and address.
#[derive(Debug)]
pub struct CodeAttempts {
    accounts: RateLimiter<i64>,
    addresses: RateLimiter<IpAddr>,
}

impl Default for CodeAttempts {
    fn default() -> Self {
        Self {
            accounts: RateLimiter::with_policy(ACCOUNT_POLICY),
            addresses: RateLimiter::with_policy(ADDRESS_POLICY),
        }
    }
}

impl CodeAttempts {
    /// How long `user_id` at `client` must wait before trying again, if it must.
    fn wait(&self, user_id: i64, client: IpAddr) -> Option<Duration> {
        match (self.accounts.check(user_id), self.addresses.check(client)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    fn failed(&self, user_id: i64, client: IpAddr) {
        self.accounts.record_failure(user_id);
        self.addresses.record_failure(client);
    }
}

/// What came of a redemption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The code granted its plan: the entitlement afterwards.
    Redeemed {
        /// The plan the code granted.
        plan: &'static str,
        /// The product's entitlement afterwards.
        entitlement: Entitlement,
    },
    /// No such code, a malformed one, or one of a disabled batch.
    Invalid,
    /// Redeemed before.
    Used {
        /// By this account.
        by_this_account: bool,
    },
    /// Too many failed attempts: try again after this long.
    RateLimited(Duration),
}

/// Redeems `typed`, a code as the user typed it, for account `user_id` (`username`, for the
/// log) asking from `client`.
pub async fn redeem(
    state: &AppState,
    user_id: i64,
    username: &str,
    typed: &str,
    actor: Actor,
    client: IpAddr,
) -> gono_server_core::Result<Outcome> {
    let attempts = &state.code_attempts;
    if let Some(wait) = attempts.wait(user_id, client) {
        return Ok(Outcome::RateLimited(wait));
    }
    let Some(code) = Code::parse(typed) else {
        attempts.failed(user_id, client);
        return Ok(Outcome::Invalid);
    };
    let redeemed = codes::redeem(
        &state.db,
        user_id,
        &code,
        actor,
        Some(client),
        db::unix_now(),
    )
    .await?;
    Ok(match redeemed {
        Redeemed::Granted {
            batch,
            entitlement,
            grant,
        } => {
            tracing::info!(
                %client,
                user = %username,
                batch = %batch,
                product = %entitlement.product,
                plan = %grant.plan,
                paid_until = entitlement.paid_until,
                "activation code redeemed"
            );
            Outcome::Redeemed {
                plan: entitlement.plan.as_str(),
                entitlement: *entitlement,
            }
        }
        Redeemed::Unknown | Redeemed::Disabled => {
            attempts.failed(user_id, client);
            tracing::info!(%client, user = %username, "activation code refused");
            Outcome::Invalid
        }
        Redeemed::Used { by_this_account } => {
            if !by_this_account {
                attempts.failed(user_id, client);
            }
            tracing::info!(%client, user = %username, by_this_account, "activation code used before");
            Outcome::Used { by_this_account }
        }
    })
}

/// `{"error": "<code>"}` with `status`.
fn error(status: u16, code: &str) -> Response {
    json(status, &serde_json::json!({ "error": code }))
}

/// `429 rate_limited` with `Retry-After`, in whole seconds.
pub fn rate_limited(wait: Duration) -> Response {
    let mut response = error(429, errors::RATE_LIMITED);
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    if let Ok(value) = HeaderValue::from_str(&seconds.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// `POST /gono/v1/codes/redeem`.
pub async fn redeem_api(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (device, username, _, client_ip) = match account_api::caller(&state, peer, &headers).await {
        Ok(caller) => caller,
        Err(response) => return *response,
    };
    let request: RedeemCode = match serde_json::from_slice(&body) {
        Ok(request) if body.len() <= MAX_BODY_BYTES => request,
        _ => return error(400, "bad_request"),
    };
    let outcome = match redeem(
        &state,
        device.user_id,
        &username,
        &request.code,
        Actor::Device,
        client_ip,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return account_api::unavailable(&err, "redeem a code"),
    };
    match outcome {
        Outcome::Redeemed { plan, entitlement } => {
            let redeemed = RedeemedCode {
                product: entitlement.product.clone(),
                plan: plan.to_owned(),
                entitlement: account_api::entitlement(
                    &entitlement,
                    account_api::grace(&state),
                    db::unix_now(),
                ),
            };
            json(200, &serde_json::to_value(redeemed).unwrap_or_default())
        }
        Outcome::Invalid => error(404, errors::CODE_INVALID),
        Outcome::Used { by_this_account } => json(
            409,
            &serde_json::to_value(CodeUsed {
                error: errors::CODE_USED.to_owned(),
                by_this_account,
            })
            .unwrap_or_default(),
        ),
        Outcome::RateLimited(wait) => rate_limited(wait),
    }
}
