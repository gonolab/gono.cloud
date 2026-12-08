//! The storage panel of the account page, and an account's storage as the account API and the
//! mini program give it: what it stores, its quota and where that comes from, and its grace
//! period while it is over its quota ([`gono_server_core::quota`]).

use gono_server_core::quota::{self, Limit, Reason, Source, Status};
use serde_json::{Value, json};

use crate::{
    admin::format_bytes,
    app::AppState,
    files::view::zoned,
    i18n::{Lang, fill},
};

/// The storage of account `user` at `now`, with its quota when the server enforces quotas.
pub(crate) async fn status(
    state: &AppState,
    user: i64,
    now: i64,
) -> gono_server_core::Result<Status> {
    match state.dav.fs().quotas() {
        Some(quotas) => quotas.status(user, now).await,
        None => Ok(Status {
            usage: quota::usage(&state.db, user).await?,
            limit: Limit::UNLIMITED,
            own: None,
            grace: None,
        }),
    }
}

/// `status` as the APIs give it (`docs/account-api.md`, `docs/wechat-miniprogram.md`).
pub(crate) fn json(status: &Status, now: i64) -> Value {
    let source = match &status.limit.source {
        Source::Own => json!({ "kind": "admin" }),
        Source::Tier { product, tier } => {
            json!({ "kind": "tier", "product": product, "tier": tier })
        }
        Source::Default => json!({ "kind": "default" }),
        Source::Unlimited => Value::Null,
    };
    json!({
        "used": status.usage.total(),
        "files": status.usage.files,
        "uploads": status.usage.uploads,
        "quota": status.limit.bytes,
        "source": source,
        "read_only": status.read_only(),
        "grace": status.grace.map(|grace| json!({
            "reason": grace.reason.as_str(),
            "since": grace.since,
            "ends_at": grace.ends_at,
            "ended": grace.ended(now),
        })),
    })
}

/// What the storage panel shows.
#[derive(Debug, Clone)]
pub struct StorageView {
    /// What the account stores.
    pub used: String,
    /// How much of it unfinished uploads hold, when they hold any.
    pub uploads: Option<String>,
    /// Its quota, or that it has none.
    pub quota: String,
    /// Where the quota comes from.
    pub source: Option<String>,
    /// The share of the quota it uses, in percent up to 100, for the bar.
    pub percent: Option<u64>,
    /// That it is read-only, and until when it may fix that.
    pub warning: Option<String>,
}

/// The storage panel of `status` at `now`, in `lang`.
pub(crate) fn view(state: &AppState, lang: Lang, status: &Status, now: i64) -> StorageView {
    let t = lang.t();
    let used = status.usage.total();
    let source = match &status.limit.source {
        Source::Own => Some(t.quota_from_admin.to_owned()),
        Source::Tier { product, .. } => Some(fill(
            t.quota_from_plan,
            &[&state.products.name(product, lang == Lang::Zh)],
        )),
        Source::Default => Some(t.quota_from_default.to_owned()),
        Source::Unlimited => None,
    };
    let percent = status.limit.bytes.map(|quota| {
        if quota == 0 {
            100
        } else {
            (u128::from(used) * 100 / u128::from(quota)).min(100) as u64
        }
    });
    let offset = crate::janitor::notice_offset(&state.products);
    let warning = match status.grace {
        Some(grace) if grace.ended(now) => {
            Some(fill(t.grace_ended, &[&zoned(lang, grace.ends_at, offset)]))
        }
        Some(grace) => Some(fill(
            match grace.reason {
                Reason::Quota => t.grace_quota,
                Reason::Service => t.grace_service,
                Reason::Unfunded => t.grace_unfunded,
            },
            &[&zoned(lang, grace.ends_at, offset)],
        )),
        None if status.read_only() => Some(t.over_quota.to_owned()),
        None => None,
    };
    StorageView {
        used: format_bytes(used),
        uploads: (status.usage.uploads > 0)
            .then(|| fill(t.storage_uploads, &[&format_bytes(status.usage.uploads)])),
        quota: status
            .limit
            .bytes
            .map_or_else(|| t.storage_unlimited.to_owned(), format_bytes),
        source,
        percent,
        warning,
    }
}
