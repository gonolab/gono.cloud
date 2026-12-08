//! `gono-cloud quota`: what accounts store, their quotas, and the cleanup of accounts whose
//! grace period ended ([`gono_server_core::quota`]).
//!
//! `cleanup` is the only way files are deleted for a quota: neither the server nor the web UI
//! runs it, and without `--yes` it only lists.

use std::{collections::HashSet, path::Path, sync::Arc};

use anyhow::{Context, bail};
use gono_server_core::{
    Config, RelPath, Username,
    audit::Actor,
    db::{self, Pool},
    email,
    products::parse_size,
    quota::{self, Grace, Plan, Quotas, Reason, Source, Upload},
    s3,
    storage::DataLayout,
    uploads,
    users::{self, User},
};

use super::{
    open_database,
    output::{format_time, print_table},
};
use crate::{
    admin::format_bytes,
    cli::QuotaCommand,
    mail::{self, Mailer as _, SmtpMailer},
};

/// Runs `gono-cloud quota`.
pub async fn run(config_path: &Path, command: QuotaCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let quotas = Quotas::new(
        pool.clone(),
        Arc::new(config.products.clone()),
        config.quota.clone(),
    );
    let result = match command {
        QuotaCommand::Show { username } => match username {
            Some(username) => show(&quotas, &users::get(&pool, &username).await?).await,
            None => list_over(&quotas).await,
        },
        QuotaCommand::Set { username, size } => {
            let user = users::get(&pool, &username).await?;
            set(&quotas, &user, &size).await
        }
        QuotaCommand::Recount { account } => recount(&config, &pool, account.as_ref()).await,
        QuotaCommand::Cleanup {
            account,
            dry_run: _,
            yes,
        } => cleanup(&config, &quotas, account.as_ref(), yes).await,
    };
    pool.close().await;
    result
}

/// Where a quota comes from, in words.
fn source(source: &Source) -> String {
    match source {
        Source::Own => "set for the account".to_owned(),
        Source::Tier { product, tier } => format!("tier {tier} of {product}"),
        Source::Default => "[quota] default".to_owned(),
        Source::Unlimited => "none".to_owned(),
    }
}

/// Why an account is in its grace period, in words.
fn reason(grace: &Grace) -> &'static str {
    match grace.reason {
        Reason::Quota => "over its quota",
        Reason::Service => "its file services ended",
        Reason::Unfunded => "its metered usage is not paid for",
    }
}

async fn show(quotas: &Quotas, user: &User) -> anyhow::Result<()> {
    let status = quotas.status(user.id, db::unix_now()).await?;
    println!("Account:   {}", user.username);
    println!(
        "Stores:    {} ({} in files, {} in unfinished uploads)",
        format_bytes(status.usage.total()),
        format_bytes(status.usage.files),
        format_bytes(status.usage.uploads)
    );
    match status.limit.bytes {
        Some(bytes) => println!(
            "Quota:     {} ({})",
            format_bytes(bytes),
            source(&status.limit.source)
        ),
        None => println!("Quota:     none"),
    }
    if status.read_only() {
        println!("Read-only: it stores more than its quota");
    }
    if let Some(grace) = status.grace {
        println!(
            "Grace:     since {}, {}; ends {}",
            format_time(grace.since),
            reason(&grace),
            format_time(grace.ends_at)
        );
    }
    Ok(())
}

async fn list_over(quotas: &Quotas) -> anyhow::Result<()> {
    let now = db::unix_now();
    let over = quota::over(quotas.pool(), quotas.config().grace_days, false, now).await?;
    if over.is_empty() {
        println!("No account is in a grace period.");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = over
        .iter()
        .map(|over| {
            vec![
                over.username.clone(),
                format_bytes(over.file_bytes),
                reason(&over.grace).to_owned(),
                format_time(over.grace.since),
                format_time(over.grace.ends_at),
                if over.grace.ended(now) { "yes" } else { "no" }.to_owned(),
            ]
        })
        .collect();
    print_table(
        &["ACCOUNT", "FILES", "WHY", "SINCE", "GRACE ENDS", "ENDED"],
        &rows,
    );
    Ok(())
}

async fn set(quotas: &Quotas, user: &User, size: &str) -> anyhow::Result<()> {
    let bytes = if size.trim().eq_ignore_ascii_case("none") {
        None
    } else {
        Some(parse_size(size).map_err(anyhow::Error::msg)?)
    };
    quota::set_own(
        quotas.pool(),
        user.id,
        bytes,
        Actor::Cli,
        None,
        None,
        db::unix_now(),
    )
    .await?;
    match bytes {
        Some(bytes) => println!(
            "{} has a quota of its own: {}.",
            user.username,
            format_bytes(bytes)
        ),
        None => println!(
            "{} has no quota of its own any more: its plans' or [quota] default apply.",
            user.username
        ),
    }
    show(quotas, user).await
}

async fn recount(config: &Config, pool: &Pool, account: Option<&Username>) -> anyhow::Result<()> {
    let accounts: Vec<User> = match account {
        Some(username) => vec![users::get(pool, username).await?],
        None => users::list(pool).await?,
    };
    let layout = DataLayout::new(&config.storage.data_dir);
    // The chunks of unfinished Nextcloud uploads, as they are on disk.
    let mut sessions = 0_u32;
    for user in &accounts {
        for session in uploads::all_of(pool, user.id).await? {
            let dir = layout.upload_session_dir(user.id, &session.upload_id);
            let bytes = tokio::task::spawn_blocking(move || chunk_bytes(&dir))
                .await?
                .with_context(|| format!("read the chunks of an upload of {}", user.username))?;
            if let Some(before) =
                uploads::set_bytes(pool, user.id, &session.upload_id, bytes).await?
                && before != bytes
            {
                sessions += 1;
                println!(
                    "{}: unfinished upload {}: {} -> {}",
                    user.username,
                    session.upload_id,
                    format_bytes(before),
                    format_bytes(bytes)
                );
            }
        }
    }
    let changed = match account {
        Some(_) => quota::recount(pool, accounts.first().map(|user| user.id)).await?,
        None => quota::recount(pool, None).await?,
    };
    for recounted in &changed {
        let name = accounts
            .iter()
            .find(|user| user.id == recounted.user_id)
            .map_or_else(
                || format!("account {}", recounted.user_id),
                |user| user.username.to_string(),
            );
        println!(
            "{name}: files {} -> {}",
            format_bytes(recounted.before),
            format_bytes(recounted.after)
        );
    }
    if changed.is_empty() && sessions == 0 {
        println!("Every account's usage was right.");
    }
    Ok(())
}

/// The bytes of the regular files in `dir`; 0 when it does not exist.
fn chunk_bytes(dir: &Path) -> std::io::Result<u64> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut bytes = 0_u64;
    for entry in entries {
        let meta = entry?.metadata()?;
        if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    Ok(bytes)
}

async fn cleanup(
    config: &Config,
    quotas: &Quotas,
    account: Option<&Username>,
    yes: bool,
) -> anyhow::Result<()> {
    let pool = quotas.pool();
    let now = db::unix_now();
    let candidates: Vec<User> = match account {
        Some(username) => vec![users::get(pool, username).await?],
        None => {
            let mut found = Vec::new();
            for over in quota::over(pool, quotas.config().grace_days, true, now).await? {
                let username = Username::new(&over.username)?;
                found.push(users::get(pool, &username).await?);
            }
            found
        }
    };
    let mut plans = Vec::new();
    for user in &candidates {
        match quota::plan_cleanup(quotas, user.id, now).await? {
            Some(plan) => plans.push((user, plan)),
            None if account.is_some() => {
                bail!("{} is not past its grace period", user.username);
            }
            None => {}
        }
    }
    if plans.is_empty() {
        println!("No account is past its grace period.");
        return Ok(());
    }
    for (_, plan) in &plans {
        print_plan(plan);
    }
    if !yes {
        println!("\nNothing was deleted. Run again with --yes to delete what is listed.");
        return Ok(());
    }
    let mailer = if config.smtp.enabled {
        Some(SmtpMailer::new(&config.smtp, &config.server.base_url).context("set up mail")?)
    } else {
        None
    };
    let fs = super::s3::tree(config, pool).await?;
    let layout = fs.layout().clone();
    for (user, shown) in &plans {
        // The account again, right before deleting: a renewal, a top-up or a paid bill since
        // the list was made keeps its files. What goes is what was shown and is still due.
        let Some(plan) = quota::plan_cleanup(quotas, user.id, db::unix_now())
            .await?
            .map(|fresh| still_due(shown, &fresh))
        else {
            println!(
                "\n{}: no longer past its grace period; nothing was deleted.",
                user.username
            );
            continue;
        };
        let identity = super::s3::owner_identity(user);
        let (mut uploads_deleted, mut files_deleted, mut bytes) = (0_usize, 0_usize, 0_u64);
        for upload in &plan.uploads {
            let deleted = match upload {
                Upload::Session { upload_id, .. } => {
                    let deleted = uploads::delete(pool, user.id, upload_id).await?;
                    remove_dir(&layout.upload_session_dir(user.id, upload_id)).await?;
                    deleted
                }
                Upload::Multipart { upload_id, .. } => {
                    let deleted = s3::delete_upload(pool, upload_id).await?;
                    remove_dir(&layout.s3_upload_dir(upload_id)).await?;
                    deleted
                }
            };
            if deleted {
                uploads_deleted += 1;
                bytes = bytes.saturating_add(upload.bytes());
            }
        }
        for file in &plan.files {
            let deleted = fs
                .delete_object_version(identity.clone(), &file.rel_path, &file.etag)
                .await
                .map_err(|err| anyhow::anyhow!("delete {}: {err}", file.rel_path))?;
            if deleted {
                files_deleted += 1;
                bytes = bytes.saturating_add(file.size);
            }
        }
        quota::record_cleanup(
            pool,
            user.id,
            uploads_deleted as u64,
            files_deleted as u64,
            bytes,
            db::unix_now(),
        )
        .await?;
        println!(
            "\n{}: deleted {files_deleted} files and {uploads_deleted} unfinished uploads, {}.",
            user.username,
            format_bytes(bytes)
        );
        if let Some(mailer) = &mailer
            && (files_deleted > 0 || uploads_deleted > 0)
        {
            tell(
                mailer,
                config,
                pool,
                user,
                files_deleted,
                uploads_deleted,
                bytes,
            )
            .await;
        }
    }
    Ok(())
}

/// What of the plan `shown` the plan `fresh`, made again right before deleting, still deletes:
/// the uploads and file versions that are in both.
fn still_due(shown: &Plan, fresh: &Plan) -> Plan {
    let upload_id = |upload: &Upload| match upload {
        Upload::Session { upload_id, .. } | Upload::Multipart { upload_id, .. } => {
            upload_id.clone()
        }
    };
    let uploads: HashSet<String> = fresh.uploads.iter().map(upload_id).collect();
    let files: HashSet<(&RelPath, &str)> = fresh
        .files
        .iter()
        .map(|file| (&file.rel_path, file.etag.as_str()))
        .collect();
    Plan {
        uploads: shown
            .uploads
            .iter()
            .filter(|upload| uploads.contains(&upload_id(upload)))
            .cloned()
            .collect(),
        files: shown
            .files
            .iter()
            .filter(|file| files.contains(&(&file.rel_path, file.etag.as_str())))
            .cloned()
            .collect(),
        ..fresh.clone()
    }
}

/// Tells `user` by mail what a cleanup deleted, if it has an address; a failure is only
/// reported.
async fn tell(
    mailer: &SmtpMailer,
    config: &Config,
    pool: &Pool,
    user: &User,
    files: usize,
    uploads: usize,
    bytes: u64,
) {
    let address = match email::address(pool, user.id).await {
        Ok(Some(address)) => address,
        Ok(None) => return,
        Err(err) => {
            eprintln!("{}: cannot read its email address: {err}", user.username);
            return;
        }
    };
    let message = mail::quota_cleaned(
        &config.server.base_url,
        user.username.as_str(),
        files,
        uploads,
        bytes,
    );
    match mailer.send(&address, &message.subject, &message.text).await {
        Ok(()) => println!("{}: told by mail.", user.username),
        Err(err) => eprintln!("{}: the mail could not be sent: {err}", user.username),
    }
}

/// Removes the directory `dir` with what it holds; nothing if it is gone.
async fn remove_dir(dir: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("remove {}", dir.display())),
    }
}

/// Prints what a cleanup of one account deletes.
fn print_plan(plan: &Plan) {
    println!(
        "\n{}: stores {}, may store {}; grace period since {} ({}) ended {}.",
        plan.username,
        format_bytes(plan.used),
        format_bytes(plan.target),
        format_time(plan.grace.since),
        reason(&plan.grace),
        format_time(plan.grace.ends_at)
    );
    if plan.is_empty() {
        println!("  Nothing to delete.");
        return;
    }
    for upload in &plan.uploads {
        match upload {
            Upload::Session { upload_id, bytes } => {
                println!("  unfinished upload  {upload_id}  {}", format_bytes(*bytes));
            }
            Upload::Multipart {
                upload_id,
                bucket,
                key,
                bytes,
            } => {
                println!(
                    "  unfinished S3 upload  {bucket}/{key} ({upload_id})  {}",
                    format_bytes(*bytes)
                );
            }
        }
    }
    for file in &plan.files {
        println!(
            "  file  {}  {}  modified {}",
            file.rel_path,
            format_bytes(file.size),
            format_time(file.mtime_ns.div_euclid(1_000_000_000))
        );
    }
    println!(
        "  {} unfinished uploads and {} files, {} in all.",
        plan.uploads.len(),
        plan.files.len(),
        format_bytes(plan.freed())
    );
}

#[cfg(test)]
mod tests {
    use gono_server_core::{
        RelPath, config::QuotaConfig, db::Text, meta::ObjectMeta, services::Services,
        users::NewUser,
    };
    use gono_server_dav::WriteCondition;

    use super::*;

    const DAY: i64 = 86_400;

    #[tokio::test]
    async fn cleanups_list_and_delete_only_with_yes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let config = Config::from_toml(&format!(
            "[server]\nbase_url = \"https://cloud.example.com\"\n\
             [storage]\ndata_dir = {:?}\n[db]\npath = {:?}\n",
            data.display().to_string(),
            dir.path().join("db").display().to_string()
        ))
        .unwrap();
        let layout = DataLayout::new(&data);
        layout.create().unwrap();
        let pool = db::testing::database(dir.path()).await;
        let username = Username::new("alice").unwrap();
        let alice = users::create(
            &pool,
            &NewUser {
                username: &username,
                display_name: "Alice",
                password_hash: "x",
                is_admin: false,
                services: Services::ALL,
            },
            |id| layout.create_user(id),
        )
        .await
        .unwrap();
        let user = users::get(&pool, &username).await.unwrap();
        let fs = super::super::s3::tree(&config, &pool).await.unwrap();
        for name in ["old.txt", "new.txt"] {
            let temp = layout.tmp_dir().join(name);
            std::fs::write(&temp, "12345678").unwrap();
            fs.put_object(
                super::super::s3::owner_identity(&user),
                &RelPath::parse(name).unwrap(),
                None,
                temp,
                ObjectMeta::default(),
                WriteCondition::Always,
            )
            .await
            .unwrap();
        }
        uploads::create(&pool, alice, "web-1", None, None, db::unix_now())
            .await
            .unwrap();
        let chunks = layout.upload_session_dir(alice, "web-1");
        std::fs::create_dir_all(&chunks).unwrap();
        std::fs::write(chunks.join("1"), "abc").unwrap();
        uploads::add_bytes(&pool, alice, "web-1", 3).await.unwrap();

        // A quota of 10 bytes, over since 400 days.
        let quotas = Quotas::new(
            pool.clone(),
            Arc::new(gono_server_core::products::testing()),
            QuotaConfig::default(),
        );
        quota::set_own(&pool, alice, Some(10), Actor::Cli, None, None, 0)
            .await
            .unwrap();
        let now = db::unix_now();
        quota::review(&quotas, now - 400 * DAY, 10).await.unwrap();

        // Without --yes it only lists.
        cleanup(&config, &quotas, Some(&username), false)
            .await
            .unwrap();
        assert_eq!(quota::usage(&pool, alice).await.unwrap().total(), 19);

        cleanup(&config, &quotas, Some(&username), true)
            .await
            .unwrap();
        let usage = quota::usage(&pool, alice).await.unwrap();
        assert_eq!((usage.files, usage.uploads), (8, 0));
        assert!(!chunks.exists());
        let files = layout.user_files(alice);
        assert!(!files.join("old.txt").exists());
        assert!(files.join("new.txt").exists());
        let details: Vec<Text> = sqlx::query_scalar(
            "SELECT details FROM audit_log WHERE user_id = ? AND kind = 'quota.cleaned'",
        )
        .bind(alice)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(details.len(), 1);
        assert!(details[0].0.contains("\"files\":1"), "{}", details[0].0);

        // It fits now: nothing more to delete, and an account not past its grace is refused.
        quota::review(&quotas, now, 10).await.unwrap();
        assert!(
            cleanup(&config, &quotas, Some(&username), true)
                .await
                .is_err()
        );
    }

    /// What was shown and is still due goes; a file written since, or kept now, stays.
    #[test]
    fn cleanups_delete_only_what_was_shown_and_is_still_due() {
        let file = |path: &str, etag: &str| quota::DoomedFile {
            rel_path: RelPath::parse(path).unwrap(),
            size: 1,
            mtime_ns: 1,
            etag: etag.to_owned(),
        };
        let session = |id: &str| Upload::Session {
            upload_id: id.to_owned(),
            bytes: 1,
        };
        let plan = |uploads: Vec<Upload>, files: Vec<quota::DoomedFile>, target: u64| Plan {
            user_id: 1,
            username: "alice".to_owned(),
            grace: Grace {
                since: 0,
                reason: Reason::Quota,
                ends_at: 1,
            },
            used: 10,
            target,
            uploads,
            files,
        };
        let shown = plan(
            vec![session("a"), session("b")],
            vec![file("one", "1"), file("two", "2"), file("three", "3")],
            0,
        );
        let fresh = plan(
            vec![session("b"), session("c")],
            vec![file("one", "1"), file("two", "2b"), file("four", "4")],
            5,
        );
        let due = still_due(&shown, &fresh);
        assert_eq!(due.uploads, [session("b")]);
        assert_eq!(due.files, [file("one", "1")]);
        assert_eq!(due.target, 5);
    }

    #[test]
    fn chunks_are_counted_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(chunk_bytes(&dir.path().join("missing")).unwrap(), 0);
        std::fs::write(dir.path().join("1"), b"abc").unwrap();
        std::fs::write(dir.path().join("2"), b"de").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert_eq!(chunk_bytes(dir.path()).unwrap(), 5);
    }
}
