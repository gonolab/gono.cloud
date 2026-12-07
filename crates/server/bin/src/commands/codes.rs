//! `gono-cloud codes ...`: batches of activation codes ([`gono_server_core::codes`]).

use std::{io::Write as _, path::Path};

use anyhow::bail;
use gono_server_core::{
    audit::Actor,
    codes::{self, Batch, Code, NewBatch},
    db, users,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::cli::CodesCommand;

/// Runs one `codes` subcommand.
pub async fn run(config_path: &Path, command: CodesCommand) -> anyhow::Result<()> {
    let (_config, pool) = open_database(config_path).await?;
    let result = match command {
        CodesCommand::Create {
            product,
            plan,
            count,
            batch,
        } => {
            let (made, codes) = codes::create(
                &pool,
                &NewBatch {
                    name: &batch,
                    product: &product,
                    plan,
                    size: count,
                    actor: Actor::Cli,
                },
                db::unix_now(),
            )
            .await?;
            let mut out = std::io::stdout().lock();
            writeln!(out, "code,product,plan,batch")?;
            for code in &codes {
                writeln!(
                    out,
                    "{code},{},{},{}",
                    made.product,
                    made.plan.as_str(),
                    made.name
                )?;
            }
            out.flush()?;
            eprintln!(
                "Made the batch {} of {} codes; each grants {} of {} once. They are not shown \
                 again: the server keeps only their digests.",
                made.name,
                made.size,
                made.plan.as_str(),
                made.product
            );
            Ok(())
        }
        CodesCommand::List => {
            let batches = codes::list(&pool).await?;
            if batches.is_empty() {
                println!("No batches.");
            } else {
                let rows: Vec<Vec<String>> = batches.iter().map(row).collect();
                print_table(
                    &[
                        "BATCH", "PRODUCT", "PLAN", "REDEEMED", "MADE", "BY", "DISABLED",
                    ],
                    &rows,
                );
            }
            Ok(())
        }
        CodesCommand::Show { code } => {
            let Some(parsed) = Code::parse(&code) else {
                bail!("not a code: 20 characters of 0-9 and A-Z without I, L, O and U");
            };
            match codes::look_up(&pool, &parsed).await? {
                None => println!("No batch has the code {parsed}."),
                Some(status) => {
                    let batch = &status.batch;
                    println!(
                        "{parsed}: batch {}, {} of {}{}",
                        batch.name,
                        batch.plan.as_str(),
                        batch.product,
                        if batch.disabled_at.is_some() {
                            " (the batch is disabled)"
                        } else {
                            ""
                        }
                    );
                    match (status.redeemed_at, status.redeemed_by) {
                        (None, _) => println!("Not redeemed."),
                        (Some(at), Some(user_id)) => {
                            let who = users::by_id(&pool, user_id).await?.map_or_else(
                                || format!("account {user_id}"),
                                |user| user.username.to_string(),
                            );
                            println!("Redeemed by {who} at {}.", format_time(at));
                        }
                        (Some(at), None) => println!(
                            "Redeemed at {} by an account that was deleted since.",
                            format_time(at)
                        ),
                    }
                }
            }
            Ok(())
        }
        CodesCommand::Disable { batch } => set_disabled(&pool, &batch, true).await,
        CodesCommand::Enable { batch } => set_disabled(&pool, &batch, false).await,
    };
    pool.close().await;
    result
}

async fn set_disabled(pool: &db::Pool, name: &str, disabled: bool) -> anyhow::Result<()> {
    let Some(batch) = codes::set_disabled(pool, name, disabled, db::unix_now()).await? else {
        bail!("no batch is named {name}");
    };
    let left = batch.size - batch.redeemed;
    if disabled {
        println!(
            "Disabled the batch {}: its {left} unused codes are refused from now on.",
            batch.name
        );
    } else {
        println!(
            "Enabled the batch {}: its {left} unused codes can be redeemed.",
            batch.name
        );
    }
    Ok(())
}

fn row(batch: &Batch) -> Vec<String> {
    vec![
        batch.name.clone(),
        batch.product.clone(),
        batch.plan.as_str().to_owned(),
        format!("{} of {}", batch.redeemed, batch.size),
        format_time(batch.created_at),
        batch.created_by.clone(),
        format_optional_time(batch.disabled_at, "-"),
    ]
}
