//! Template T4 of Gono Cloud: **storage plans** (容量套餐). Storage by size on top of a free
//! quota. The engine does all of that from the configuration (`gono-cloud.toml` next to this
//! crate): quotas, writes refused over them, the grace period after a lapse and its notices. So
//! the plugin is optional. This sample adds a rule before a plan is bought (`may-buy`), driven by
//! `[products.<slug>.settings]` and off unless set:
//!
//! - **A smaller size waits for the larger one's end**: with `sizes_gb` (the size of each plan),
//!   an account whose larger plan runs cannot buy a smaller plan until the last
//!   `smaller_window_days` days of its time. The engine runs a smaller plan only after the larger
//!   one ends, so a buyer who takes it for a switch pays for months that start later, and finds
//!   the account read-only over the smaller size then; inside the window it is the renewal it is
//!   meant to be. The same size (another period) and larger sizes (upgrades) are not held back.
//!
//! The plan's size comes from the settings because a purchase names its plan, not its tier.
//! The plugin keeps no state. Copy the directory, rename the crate, change what your product
//! needs, then build it with `cargo build --release --target wasm32-wasip2` and pin the
//! component in the configuration (`gono-cloud plugin check` prints its SHA-256).
//! `docs/plugins.md` explains every hook.

use std::collections::BTreeMap;

use gono_plugin_sdk::product::{Product, Purchase, accounts, commerce};
use gono_plugin_sdk::types::Refusal;
use gono_plugin_sdk::{now, settings};
use serde::Deserialize;

/// Seconds of a day.
const DAY: i64 = 86_400;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The size of each plan, in GB, by the plan's id. Plans left out are never held back.
    pub sizes_gb: BTreeMap<String, u64>,
    /// The days before the end of a larger plan's time in which a smaller plan may be bought.
    pub smaller_window_days: u32,
}

fn load() -> Settings {
    match settings() {
        Ok(settings) => settings,
        Err(error) => {
            gono_plugin_sdk::warn!("the settings are not what the template reads: {error}");
            Settings::default()
        }
    }
}

/// Whether buying `plan` at `now` is held back: the account's plan `held` runs until
/// `paid_until`, is larger, and ends after the window. The sizes of both must be known.
pub fn waits(settings: &Settings, held: &str, paid_until: i64, plan: &str, now: i64) -> bool {
    let (Some(held_size), Some(size)) = (settings.sizes_gb.get(held), settings.sizes_gb.get(plan))
    else {
        return false;
    };
    let window = i64::from(settings.smaller_window_days) * DAY;
    size < held_size && paid_until > now.saturating_add(window)
}

/// `YYYY-MM-DD` of UNIX seconds, in UTC.
pub fn date(secs: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = secs.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The refusal, in the account's language: its `held_gb` plan runs until `paid_until`, and a
/// smaller one may be bought `window_days` before that.
pub fn smaller_size(zh: bool, held_gb: u64, paid_until: i64, window_days: u32) -> Refusal {
    let from = date(paid_until.saturating_sub(i64::from(window_days) * DAY));
    let until = date(paid_until);
    let message = if zh {
        format!(
            "当前 {held_gb} GB 套餐到 {until} 结束，较小的套餐要等它结束后才开始。请在 {from} \
             之后购买，或选择同样大小或更大的套餐。"
        )
    } else {
        format!(
            "Your {held_gb} GB plan runs until {until}, and a smaller plan would start only after \
             it. Buy it from {from} on, or choose the same size or a larger one."
        )
    };
    Refusal {
        code: "smaller-size".into(),
        message,
    }
}

struct StoragePlans;

impl Product for StoragePlans {
    fn may_buy(purchase: Purchase) -> Result<(), Refusal> {
        let settings = load();
        if !settings.sizes_gb.contains_key(&purchase.plan) {
            return Ok(());
        }
        let Some(entitlement) = commerce::get_entitlement(purchase.account) else {
            return Ok(());
        };
        if !waits(
            &settings,
            &entitlement.plan,
            entitlement.paid_until,
            &purchase.plan,
            now(),
        ) {
            return Ok(());
        }
        let zh = accounts::get(purchase.account).is_some_and(|account| account.language == "zh");
        let held_gb = settings.sizes_gb[&entitlement.plan];
        Err(smaller_size(
            zh,
            held_gb,
            entitlement.paid_until,
            settings.smaller_window_days,
        ))
    }
}

// The hooks it overrides: the server calls only these.
gono_plugin_sdk::export_product!(StoragePlans, hooks: [may_buy]);

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn settings() -> Settings {
        serde_json::from_value(serde_json::json!({
            "sizes_gb": {"s50-month": 50, "s200-year": 200, "t1-year": 1000},
            "smaller_window_days": 30,
        }))
        .unwrap()
    }

    #[test]
    fn a_smaller_plan_waits_for_the_window() {
        let settings = settings();
        let end = NOW + 100 * DAY;
        assert!(waits(&settings, "t1-year", end, "s50-month", NOW));
        assert!(!waits(
            &settings,
            "t1-year",
            end,
            "s50-month",
            end - 30 * DAY
        ));
        // Larger, the same, or a size the settings do not know.
        assert!(!waits(&settings, "s200-year", end, "t1-year", NOW));
        assert!(!waits(&settings, "s200-year", end, "s200-year", NOW));
        assert!(!waits(&settings, "s200-year", end, "s5-month", NOW));
        assert!(!waits(&settings, "trial", end, "s50-month", NOW));
        // Nothing runs any more.
        assert!(!waits(&settings, "t1-year", NOW - DAY, "s50-month", NOW));
    }

    #[test]
    fn the_refusal_names_the_dates() {
        let refusal = smaller_size(false, 1000, 1_800_000_000, 30);
        assert_eq!(refusal.code, "smaller-size");
        assert!(
            refusal
                .message
                .contains("1000 GB plan runs until 2027-01-15")
        );
        assert!(refusal.message.contains("from 2026-12-16 on"));
        assert!(
            smaller_size(true, 50, 1_800_000_000, 0)
                .message
                .contains("2027-01-15 之后")
        );
    }

    #[test]
    fn dates_are_utc_days() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"sizes": {}})).is_err());
    }
}
