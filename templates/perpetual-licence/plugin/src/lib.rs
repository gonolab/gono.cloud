//! Template T2 of Gono Cloud: a **perpetual licence** (买断 + 升级期). An app's tier for good,
//! with months of updates that holders renew. The engine does all of that from the configuration
//! (`gono-cloud.toml` next to this crate), so the plugin is optional. This sample changes the
//! update period a purchase gives (`adjust-grant`), each rule driven by
//! `[products.<slug>.settings]` and off unless set:
//!
//! - **Renewing on time**: with `early_renewal_months`, a holder who pays to renew its licence's
//!   updates while they still run gets that many months more, so renewing early never loses
//!   time and is worth a little more.
//! - **A launch offer**: with `launch_months` and `launch_until` (RFC 3339), every licence,
//!   renewal or upgrade paid before then gets that many months more.
//!
//! Only paid orders get more: codes, trials and an admin's grants stay as the plan says. Every
//! order of this template is of a perpetual plan; in a product that sells periods as well, the
//! rules would lengthen those too, so check `grant.plan` first.
//!
//! The plugin keeps no state: the account's entitlement tells whether a purchase renews a licence
//! whose updates still run. Copy the directory, rename the crate, change what your product needs,
//! then build it with `cargo build --release --target wasm32-wasip2` and pin the component in the
//! configuration (`gono-cloud plugin check` prints its SHA-256). `docs/plugins.md` explains every
//! hook.

use gono_plugin_sdk::product::{Grant, GrantSource, Product, commerce};
use gono_plugin_sdk::{now, settings, time};
use serde::Deserialize;

/// `[products.<slug>.settings]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Months of updates a renewal paid while the updates still run adds; 0 for none.
    pub early_renewal_months: u32,
    /// Months of updates the launch offer adds; 0 for none.
    pub launch_months: u32,
    /// The end of the launch offer, such as `2027-03-31T23:59:59+08:00`.
    pub launch_until: Option<String>,
}

impl Settings {
    /// The end of the launch offer in UNIX seconds, if it has one that parses.
    pub fn launch_end(&self) -> Option<i64> {
        self.launch_until.as_deref().and_then(time::parse_rfc3339)
    }
}

fn load() -> Settings {
    match settings::<Settings>() {
        Ok(settings) => {
            if settings.launch_until.is_some() && settings.launch_end().is_none() {
                gono_plugin_sdk::warn!(
                    "launch_until is no RFC 3339 time, such as 2027-03-31T23:59:59+08:00: no launch offer"
                );
            }
            settings
        }
        Err(error) => {
            gono_plugin_sdk::warn!("the settings are not what the template reads: {error}");
            Settings::default()
        }
    }
}

/// Whether buying `plan` renews the updates of a licence whose updates still run at `now`: the
/// account's entitlement is of that plan (`held_plan`) and runs until after now.
///
/// The entitlement names the plan that runs now, which is the licence's while no period of a
/// tier as high runs (such as a free trial of a higher tier); a holder in such a trial is not
/// seen as renewing.
pub fn renews_early(held_plan: &str, updates_until: i64, plan: &str, now: i64) -> bool {
    held_plan == plan && updates_until > now
}

/// The months of updates the rules add to a paid order at `now`, and the note for the audit
/// log: `renewing` says whether it renews a licence whose updates still run.
pub fn extra_months(settings: &Settings, renewing: bool, now: i64) -> (u32, Option<String>) {
    let mut months = 0u32;
    let mut notes = Vec::new();
    if renewing && settings.early_renewal_months > 0 {
        months = months.saturating_add(settings.early_renewal_months);
        notes.push(format!(
            "renewed before the updates ended: {} more months",
            settings.early_renewal_months
        ));
    }
    if settings.launch_months > 0 && settings.launch_end().is_some_and(|end| now < end) {
        months = months.saturating_add(settings.launch_months);
        notes.push(format!(
            "launch offer: {} more months",
            settings.launch_months
        ));
    }
    let note = (!notes.is_empty()).then(|| notes.join("; "));
    (months, note)
}

struct PerpetualLicence;

impl Product for PerpetualLicence {
    fn adjust_grant(mut grant: Grant) -> Grant {
        if grant.source != GrantSource::Order {
            return grant;
        }
        let settings = load();
        if settings.early_renewal_months == 0 && settings.launch_months == 0 {
            return grant;
        }
        let now = now();
        // The entitlement before this grant: the licence being renewed, if any.
        let renewing = settings.early_renewal_months > 0
            && commerce::get_entitlement(grant.account).is_some_and(|entitlement| {
                renews_early(&entitlement.plan, entitlement.paid_until, &grant.plan, now)
            });
        let (months, note) = extra_months(&settings, renewing, now);
        if months > 0 {
            // A perpetual plan's grant is its months of updates.
            grant.months = grant.months.saturating_add(months);
            grant.note = note;
        }
        grant
    }
}

// The hooks it overrides: the server calls only these.
gono_plugin_sdk::export_product!(PerpetualLicence, hooks: [adjust_grant]);

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn only_a_running_licence_of_the_same_plan_is_renewed_early() {
        assert!(renews_early("pro", NOW + 1, "pro", NOW));
        assert!(!renews_early("pro", NOW, "pro", NOW));
        assert!(!renews_early("standard", NOW + 1, "pro", NOW));
    }

    #[test]
    fn the_rules_add_up() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "early_renewal_months": 2,
            "launch_months": 6,
            "launch_until": "2027-03-31T23:59:59+08:00",
        }))
        .unwrap();
        let end = settings.launch_end().unwrap();
        assert_eq!(
            extra_months(&settings, true, end - 1),
            (
                8,
                Some(
                    "renewed before the updates ended: 2 more months; launch offer: 6 more months"
                        .to_owned()
                )
            )
        );
        assert_eq!(
            extra_months(&settings, true, end),
            (
                2,
                Some("renewed before the updates ended: 2 more months".to_owned())
            )
        );
        assert_eq!(extra_months(&settings, false, end), (0, None));
        assert_eq!(extra_months(&Settings::default(), true, NOW), (0, None));
    }

    #[test]
    fn a_launch_without_an_end_is_off() {
        let settings = Settings {
            launch_months: 6,
            launch_until: Some("next spring".into()),
            ..Settings::default()
        };
        assert_eq!(extra_months(&settings, false, NOW), (0, None));
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(serde_json::from_value::<Settings>(serde_json::json!({"launch": 3})).is_err());
    }
}
