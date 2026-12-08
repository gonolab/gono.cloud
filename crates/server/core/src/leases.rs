//! Leases of periodic jobs (`job_leases`, D33): the commerce engine may run on several
//! instances at once, and each periodic job (the janitor's cleanup pass, reminders, product
//! events, payment queries) must run on one of them at a time.
//!
//! An instance runs a job only after it [claimed](claim) the job's lease: a row per job that
//! names its holder and until when it holds it. A claim is one conditional `UPDATE` (the lease
//! is free once `until` passed, or is the claimer's own already), which SQLite and MySQL 5.7
//! both make atomic: no `SKIP LOCKED` is needed. A holder that dies loses its lease when it
//! runs out; a job whose run outlives its lease [renews](claim) it. Leases are not released at
//! the end of a run: a job claimed for its interval runs once per interval across instances.

use std::sync::OnceLock;

use crate::{
    db::{self, Pool},
    error::Result,
};

/// The longest job name.
pub const MAX_JOB_BYTES: usize = 64;

/// This process's name as a lease holder: random, made once per process, so that two
/// instances on one host never share it.
pub fn instance() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| {
        let bytes: [u8; 8] = rand::random();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// Claims the lease of `job` for `holder` until `now + secs`, if it is free at `now` or is
/// `holder`'s already (which renews it). Returns whether `holder` holds it now.
pub async fn claim(pool: &Pool, job: &str, holder: &str, secs: i64, now: i64) -> Result<bool> {
    debug_assert!(!job.is_empty() && job.len() <= MAX_JOB_BYTES);
    let mut tx = db::begin_immediate(pool).await?;
    // The row of a job claimed for the first time; another instance may have made it already.
    sqlx::query(tx.backend().pick(
        "INSERT OR IGNORE INTO job_leases (job, holder, until) VALUES (?, '', 0)",
        "INSERT INTO job_leases (job, holder, until) VALUES (?, '', 0) \
         ON DUPLICATE KEY UPDATE job = job",
    ))
    .bind(job)
    .execute(&mut *tx)
    .await?;
    let claimed = sqlx::query(
        "UPDATE job_leases SET holder = ?, until = ? \
         WHERE job = ? AND (until <= ? OR holder = ?)",
    )
    .bind(holder)
    .bind(now.saturating_add(secs))
    .bind(job)
    .bind(now)
    .bind(holder)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(claimed)
}

/// Gives up `holder`'s lease of `job`, so that any instance may claim it at once. Returns
/// whether `holder` held it.
pub async fn release(pool: &Pool, job: &str, holder: &str) -> Result<bool> {
    let mut tx = db::begin_immediate(pool).await?;
    let released = sqlx::query("UPDATE job_leases SET until = 0 WHERE job = ? AND holder = ?")
        .bind(job)
        .bind(holder)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(released)
}

/// A lease as the admin UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    /// The job.
    pub job: String,
    /// Who holds it (or held it last).
    pub holder: String,
    /// Until when, UNIX seconds; past: free.
    pub until: i64,
}

/// Every job's lease, by job.
pub async fn list(pool: &Pool) -> Result<Vec<Lease>> {
    let rows: Vec<(db::Text, db::Text, i64)> =
        sqlx::query_as("SELECT job, holder, until FROM job_leases ORDER BY job")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(job, holder, until)| Lease {
            job: job.0,
            holder: holder.0,
            until,
        })
        .collect())
}
