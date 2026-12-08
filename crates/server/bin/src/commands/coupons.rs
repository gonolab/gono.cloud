//! `gono-cloud coupons ...`: coupons made in bulk ([`gono_server_core::coupons`]).

use std::{io::Write as _, path::Path};

use anyhow::{Context as _, bail};
use gono_server_core::{
    audit::Actor,
    coupons::{self, Batch, NewBatch, Off, Terms},
    db, sales,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::cli::CouponsCommand;

/// Runs one `coupons` subcommand.
pub async fn run(config_path: &Path, command: CouponsCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let result = async {
        match command {
            CouponsCommand::Create {
                product,
                batch,
                count,
                percent_off,
                amount_off,
                currency,
                plans,
                uses,
                per_account,
                starts,
                ends,
            } => {
                let off = match (percent_off, amount_off) {
                    (Some(percent), _) => Off::Percent(percent),
                    (None, Some(amount)) => Off::Amount(
                        sales::parse_price(&amount)
                            .map_err(|err| anyhow::anyhow!("--amount-off {err}"))?,
                    ),
                    (None, None) => bail!("give --percent-off or --amount-off"),
                };
                let terms = Terms {
                    off,
                    plans,
                    currencies: currency.into_iter().collect(),
                    uses,
                    per_account,
                    starts: moment("--starts", starts.as_deref())?,
                    ends: moment("--ends", ends.as_deref())?,
                };
                let codes = coupons::create(
                    &pool,
                    &config.products,
                    &NewBatch {
                        product: &product,
                        batch: &batch,
                        count,
                        terms,
                        actor: Actor::Cli,
                    },
                    db::unix_now(),
                )
                .await?;
                let mut out = std::io::stdout().lock();
                writeln!(out, "coupon,product,batch")?;
                for code in &codes {
                    writeln!(out, "{},{product},{batch}", coupons::grouped(code))?;
                }
                out.flush()?;
                eprintln!(
                    "Made the batch {batch} of {} coupons for {product}.",
                    codes.len()
                );
                Ok(())
            }
            CouponsCommand::List => {
                let batches = coupons::batches(&pool).await?;
                if batches.is_empty() {
                    println!("No batches.");
                } else {
                    let rows: Vec<Vec<String>> = batches.iter().map(row).collect();
                    print_table(
                        &[
                            "BATCH", "PRODUCT", "TERMS", "USES", "COUPONS", "MADE", "BY",
                            "DISABLED",
                        ],
                        &rows,
                    );
                }
                let mut configured = Vec::new();
                for product in config.products.licence_only() {
                    for coupon in &product.coupons {
                        configured.push(vec![
                            coupon.id.clone(),
                            product.slug.clone(),
                            terms_text(&coupon.terms()),
                            coupons::uses_of(&pool, &product.slug, &coupon.id)
                                .await?
                                .to_string(),
                        ]);
                    }
                }
                if !configured.is_empty() {
                    println!();
                    println!("In the configuration:");
                    print_table(&["COUPON", "PRODUCT", "TERMS", "USES"], &configured);
                }
                Ok(())
            }
            CouponsCommand::Show { batch } => {
                let codes = coupons::codes_of(&pool, &batch).await?;
                if codes.is_empty() {
                    bail!("no batch is named {batch}");
                }
                println!("coupon,uses");
                for (code, uses) in codes {
                    println!("{},{uses}", coupons::grouped(&code));
                }
                Ok(())
            }
            CouponsCommand::Disable { batch } => set_disabled(&pool, &batch, true).await,
            CouponsCommand::Enable { batch } => set_disabled(&pool, &batch, false).await,
        }
    }
    .await;
    pool.close().await;
    result
}

/// The moment `text` of option `option`, if given.
fn moment(option: &str, text: Option<&str>) -> anyhow::Result<Option<i64>> {
    text.map(|text| {
        sales::parse_moment(text).with_context(|| {
            format!(
                "{option} must be a date and time with its offset, like 2027-01-15T00:00:00+08:00"
            )
        })
    })
    .transpose()
}

async fn set_disabled(pool: &db::Pool, batch: &str, disabled: bool) -> anyhow::Result<()> {
    if !coupons::set_disabled(pool, batch, disabled, db::unix_now()).await? {
        bail!("no batch is named {batch}");
    }
    if disabled {
        println!("Disabled the batch {batch}: its coupons no longer apply.");
    } else {
        println!("Enabled the batch {batch}: its coupons apply again.");
    }
    Ok(())
}

/// "20% off, plans year, until 2027-01-31 15:59 UTC, 100 uses, 1 per account".
fn terms_text(terms: &Terms) -> String {
    let mut parts = vec![match terms.off {
        Off::Percent(percent) => format!("{percent}% off"),
        Off::Amount(amount) => format!(
            "{}.{:02} {} off",
            amount / 100,
            amount % 100,
            terms.currencies.first().map_or("", String::as_str)
        ),
    }];
    if !terms.plans.is_empty() {
        parts.push(format!("plans {}", terms.plans.join(" ")));
    }
    if !terms.currencies.is_empty() {
        parts.push(terms.currencies.join(" "));
    }
    if let Some(starts) = terms.starts {
        parts.push(format!("from {}", format_time(starts)));
    }
    if let Some(ends) = terms.ends {
        parts.push(format!("until {}", format_time(ends)));
    }
    if let Some(uses) = terms.uses {
        parts.push(format!("{uses} uses"));
    }
    if let Some(per_account) = terms.per_account {
        parts.push(format!("{per_account} per account"));
    }
    parts.join(", ")
}

fn row(batch: &Batch) -> Vec<String> {
    vec![
        batch.name.clone(),
        batch.product.clone(),
        terms_text(&batch.terms),
        batch.uses.to_string(),
        batch.size.to_string(),
        format_time(batch.created_at),
        batch.created_by.clone(),
        format_optional_time(batch.disabled_at, "-"),
    ]
}
