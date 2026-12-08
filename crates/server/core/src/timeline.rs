//! The time line of an entitlement, laid out from its grants ([`layout`]).
//!
//! Every grant is a bucket of seconds of one tier. Time is taken from the buckets as it passes:
//! at any moment from the bucket of the **highest rank** that has time left, and among buckets of
//! one rank from the **oldest** grant first. So:
//!
//! - a grant of the tier that runs extends it (it waits behind the older grants of the tier);
//! - a grant of a **lower** tier waits until the higher tiers' time is used up: a downgrade
//!   starts when the current period ends;
//! - a grant of a **higher** tier starts at once, and the time it interrupts resumes after it;
//! - time no bucket covers is a gap: the entitlement is lapsed then.
//!
//! An upgrade order goes further: it consumes the rest of the lower tiers' buckets
//! ([`crate::quotes`], its credit), which the grants record as cut. Revoked grants (full
//! refunds) are left out of the layout, as if they had never been made, and so are the seconds
//! partial refunds took off a grant. The layout depends only on the grants, never on the
//! current time: it is computed when a grant changes and kept (`entitlement_periods`).

use std::collections::HashMap;

/// A grant as the layout sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// The grant's id: older grants have smaller ids.
    pub grant_id: i64,
    /// When it was made: its time cannot run before.
    pub granted_at: i64,
    /// Its tier's rank when it was made.
    pub rank: i64,
    /// The seconds it holds: its length, less what refunds took off and what an upgrade cut.
    pub secs: i64,
    /// Its tier, by ID.
    pub tier: String,
    /// Its plan, by ID.
    pub plan: String,
    /// Where it came from (`admin`, `code`, `order`, `trial`, ...).
    pub source: String,
}

/// A stretch of time one grant covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    /// The grant.
    pub grant_id: i64,
    /// Its tier.
    pub tier: String,
    /// Its plan.
    pub plan: String,
    /// Its source.
    pub source: String,
    /// When the stretch starts, UNIX seconds.
    pub starts_at: i64,
    /// When it ends, after `starts_at`.
    pub ends_at: i64,
}

/// What the buckets hold at a moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Left {
    /// The seconds each grant made by then has left, by grant id; a used-up grant has 0.
    pub secs: HashMap<i64, i64>,
}

impl Left {
    /// The seconds grant `grant_id` has left; 0 for a grant not made by then.
    pub fn of(&self, grant_id: i64) -> i64 {
        self.secs.get(&grant_id).copied().unwrap_or(0)
    }
}

/// The time line of `buckets`: their periods in time order, every one longer than nothing,
/// and consecutive stretches of one grant merged.
pub fn layout(buckets: &[Bucket]) -> Vec<Period> {
    run(buckets, None).0
}

/// What each bucket made at or before `at` has left at `at`, and the periods until then.
pub fn left_at(buckets: &[Bucket], at: i64) -> (Vec<Period>, Left) {
    run(buckets, Some(at))
}

/// Runs the buckets' time until `until` (or until every bucket is used up).
fn run(buckets: &[Bucket], until: Option<i64>) -> (Vec<Period>, Left) {
    let mut order: Vec<&Bucket> = buckets.iter().collect();
    order.sort_by_key(|bucket| (bucket.granted_at, bucket.grant_id));
    let mut periods: Vec<Period> = Vec::new();
    // The buckets made so far, with what each has left.
    let mut pool: Vec<(&Bucket, i64)> = Vec::new();
    let mut now = order.first().map_or(0, |bucket| bucket.granted_at);
    for bucket in order {
        if until.is_some_and(|until| bucket.granted_at > until) {
            break;
        }
        advance(&mut pool, &mut periods, &mut now, bucket.granted_at);
        now = now.max(bucket.granted_at);
        pool.push((bucket, bucket.secs.max(0)));
    }
    advance(&mut pool, &mut periods, &mut now, until.unwrap_or(i64::MAX));
    let left = Left {
        secs: pool
            .iter()
            .map(|(bucket, left)| (bucket.grant_id, *left))
            .collect(),
    };
    (periods, left)
}

/// Spends the pool's time from `now` until `target`, highest rank first and oldest first, and
/// records the periods. Time no bucket covers is skipped.
fn advance<'a>(
    pool: &mut [(&'a Bucket, i64)],
    periods: &mut Vec<Period>,
    now: &mut i64,
    target: i64,
) {
    while *now < target {
        let Some((bucket, left)) = pool
            .iter_mut()
            .filter(|(_, left)| *left > 0)
            .max_by(|(a, _), (b, _)| a.rank.cmp(&b.rank).then(b.grant_id.cmp(&a.grant_id)))
        else {
            *now = target;
            return;
        };
        let run = (*left).min(target.saturating_sub(*now));
        let end = now.saturating_add(run);
        match periods.last_mut() {
            Some(last) if last.grant_id == bucket.grant_id && last.ends_at == *now => {
                last.ends_at = end;
            }
            _ => periods.push(Period {
                grant_id: bucket.grant_id,
                tier: bucket.tier.clone(),
                plan: bucket.plan.clone(),
                source: bucket.source.clone(),
                starts_at: *now,
                ends_at: end,
            }),
        }
        *left -= run;
        *now = end;
    }
}

/// The period around `at`, if one covers it.
pub fn period_at(periods: &[Period], at: i64) -> Option<&Period> {
    periods
        .iter()
        .find(|period| period.starts_at <= at && at < period.ends_at)
}

/// Where the run of the tier at `at` ends: the end of the periods of that tier that follow
/// one another without a gap from the period around `at`. `None` when no period covers `at`.
pub fn tier_until(periods: &[Period], at: i64) -> Option<i64> {
    let index = periods
        .iter()
        .position(|period| period.starts_at <= at && at < period.ends_at)?;
    let tier = &periods[index].tier;
    let mut end = periods[index].ends_at;
    for period in &periods[index + 1..] {
        if period.starts_at != end || period.tier != *tier {
            break;
        }
        end = period.ends_at;
    }
    Some(end)
}

/// The tier that follows the run of the tier at `at` without a gap, if another one does.
pub fn next_tier(periods: &[Period], at: i64) -> Option<&str> {
    let end = tier_until(periods, at)?;
    periods
        .iter()
        .find(|period| period.starts_at == end)
        .map(|period| period.tier.as_str())
}

/// The end of the last period: when the entitlement is paid until.
pub fn end(periods: &[Period]) -> Option<i64> {
    periods.iter().map(|period| period.ends_at).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn bucket(id: i64, at: i64, rank: i64, days: i64) -> Bucket {
        Bucket {
            grant_id: id,
            granted_at: at,
            rank,
            secs: days * DAY,
            tier: format!("t{rank}"),
            plan: format!("p{id}"),
            source: "admin".to_owned(),
        }
    }

    fn spans(periods: &[Period]) -> Vec<(i64, i64, i64)> {
        periods
            .iter()
            .map(|p| (p.grant_id, p.starts_at / DAY, p.ends_at / DAY))
            .collect()
    }

    #[test]
    fn grants_of_one_tier_follow_one_another() {
        let buckets = [bucket(1, 0, 0, 30), bucket(2, 10 * DAY, 0, 30)];
        assert_eq!(spans(&layout(&buckets)), [(1, 0, 30), (2, 30, 60)]);
        // A grant made after a lapse starts when it is made.
        let buckets = [bucket(1, 0, 0, 30), bucket(2, 40 * DAY, 0, 30)];
        assert_eq!(spans(&layout(&buckets)), [(1, 0, 30), (2, 40, 70)]);
    }

    #[test]
    fn a_higher_tier_interrupts_and_a_lower_one_waits() {
        // Basic for 30 days; Pro granted on day 10 for 7 days: Pro at once, Basic resumes.
        let buckets = [bucket(1, 0, 1, 30), bucket(2, 10 * DAY, 2, 7)];
        let periods = layout(&buckets);
        assert_eq!(spans(&periods), [(1, 0, 10), (2, 10, 17), (1, 17, 37)]);
        assert_eq!(tier_until(&periods, 12 * DAY), Some(17 * DAY));
        assert_eq!(next_tier(&periods, 12 * DAY), Some("t1"));
        assert_eq!(end(&periods), Some(37 * DAY));
        // Pro for 30 days; Basic granted on day 10: after Pro.
        let buckets = [bucket(1, 0, 2, 30), bucket(2, 10 * DAY, 1, 30)];
        let periods = layout(&buckets);
        assert_eq!(spans(&periods), [(1, 0, 30), (2, 30, 60)]);
        assert_eq!(period_at(&periods, 31 * DAY).unwrap().tier, "t1");
        assert_eq!(tier_until(&periods, 0), Some(30 * DAY));
        assert!(period_at(&periods, 60 * DAY).is_none());
        assert!(tier_until(&periods, 60 * DAY).is_none());
    }

    #[test]
    fn what_is_left_at_a_moment() {
        let buckets = [
            bucket(1, 0, 1, 30),
            bucket(2, 5 * DAY, 1, 30),
            bucket(3, 10 * DAY, 2, 7),
        ];
        let (periods, left) = left_at(&buckets, 12 * DAY);
        assert_eq!(spans(&periods), [(1, 0, 10), (3, 10, 12)]);
        assert_eq!(left.of(1), 20 * DAY);
        assert_eq!(left.of(2), 30 * DAY);
        assert_eq!(left.of(3), 5 * DAY);
        assert_eq!(left.of(4), 0);
        // Buckets made later are not counted.
        let (_, left) = left_at(&buckets, 7 * DAY);
        assert_eq!(left.of(3), 0);
        assert_eq!(left.of(1), 23 * DAY);
    }

    #[test]
    fn empty_buckets_and_none() {
        assert!(layout(&[]).is_empty());
        let mut empty = bucket(1, 0, 1, 0);
        empty.secs = 0;
        assert!(layout(&[empty.clone()]).is_empty());
        assert_eq!(spans(&layout(&[empty, bucket(2, DAY, 0, 1)])), [(2, 1, 2)]);
    }
}
