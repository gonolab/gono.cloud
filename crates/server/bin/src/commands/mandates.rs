//! `gono-cloud mandates ...`: auto-renewals ([`gono_server_core::mandates`], design 5.7). An
//! admin lists them, shows one with its history and orders, and cancels a live one: it ends as
//! [`EndReason::Admin`], is cancelled at its payment channel, whose plugin this command loads
//! (a running server asks the channel again if it fails), is audited as `mandate.cancelled` by
//! the command line, and the account is told by mail (`[smtp]`) and in the mini program.
//! Mandates of bills (D42) are listed as `<metered product> bills`, with their cap for a price.

use std::{path::Path, sync::Arc};

use anyhow::{Context, bail};
use gono_server_core::{
    Config,
    audit::Actor,
    db,
    mandates::{self, EndReason, Mandate, Pays, State},
    orders, users,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::{
    cli::MandatesCommand,
    mail::{Mailer, SmtpMailer},
    payments::Engine,
};

/// Runs one `mandates` subcommand.
pub async fn run(config_path: &Path, command: MandatesCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let result = async {
        match command {
            MandatesCommand::List {
                account,
                state,
                limit,
            } => {
                let state = match state.as_deref() {
                    None => None,
                    Some(text) => match State::parse(text) {
                        Some(state) => Some(state),
                        None => bail!(
                            "--state is pending, active, awaiting_consent, cancelled or ended"
                        ),
                    },
                };
                let listed = match &account {
                    Some(name) => {
                        let Some(user) = users::find(&pool, name).await? else {
                            bail!("there is no account {name}");
                        };
                        let mut of_user = mandates::of_user(&pool, user.id).await?;
                        of_user.retain(|mandate| state.is_none_or(|state| mandate.state == state));
                        of_user.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
                        of_user
                    }
                    None => mandates::latest(&pool, state, None, limit).await?,
                };
                if listed.is_empty() {
                    println!("No auto-renewals.");
                    return Ok(());
                }
                let mut rows = Vec::with_capacity(listed.len());
                for mandate in &listed {
                    rows.push(vec![
                        mandate.id.to_string(),
                        mandate.number.clone(),
                        format_time(mandate.created_at),
                        account_name(&pool, mandate.user_id).await?,
                        format!("{} {}", mandate.product, mandate.plan),
                        price(mandate),
                        mandate.state.as_str().to_owned(),
                        mandate.channel.clone(),
                    ]);
                }
                print_table(
                    &[
                        "MANDATE", "NUMBER", "MADE", "ACCOUNT", "WHAT", "PRICE", "STATE", "CHANNEL",
                    ],
                    &rows,
                );
                Ok(())
            }
            MandatesCommand::Show { mandate } => {
                let mandate = find(&pool, &mandate).await?;
                println!(
                    "Mandate {} ({}): {} {}",
                    mandate.id, mandate.number, mandate.product, mandate.plan
                );
                println!("Account:   {}", account_name(&pool, mandate.user_id).await?);
                println!(
                    "Pays:      {}",
                    match mandate.pays {
                        Pays::Plan => "the plan's periods",
                        Pays::Bills => "the postpaid bills, up to the price (its cap) each",
                    }
                );
                println!("State:     {}", mandate.state.as_str());
                println!(
                    "Channel:   {}{}",
                    mandate.channel,
                    mandate
                        .channel_ref
                        .as_deref()
                        .map_or(String::new(), |reference| format!(" ({reference})"))
                );
                println!("Price:     {}", price(&mandate));
                if let Some(trial) = &mandate.trial {
                    println!("Trial:     {trial}");
                }
                println!("Made:      {}", format_time(mandate.created_at));
                match mandate.state {
                    State::Pending => {
                        println!("Sign by:   {}", format_time(mandate.expires_at));
                    }
                    State::Active | State::AwaitingConsent if mandate.pays == Pays::Bills => {
                        println!(
                            "Signed:    {}",
                            format_optional_time(mandate.signed_at, "-")
                        );
                        println!("Next step: {}", format_optional_time(mandate.next_at, "-"));
                        if mandate.failures > 0 {
                            println!("Failures:  {} bills in a row", mandate.failures);
                        }
                    }
                    State::Active | State::AwaitingConsent => {
                        println!(
                            "Signed:    {}",
                            format_optional_time(mandate.signed_at, "-")
                        );
                        let paid_until = mandates::paid_until(
                            &pool,
                            &config.products,
                            mandate.user_id,
                            &mandate.product,
                            db::unix_now(),
                        )
                        .await?;
                        println!("Paid until: {}", format_time(paid_until));
                        println!("Next step: {}", format_optional_time(mandate.next_at, "-"));
                        if mandate.failures > 0 {
                            println!("Failures:  {}", mandate.failures);
                        }
                    }
                    State::Cancelled | State::Ended => {
                        println!(
                            "Signed:    {}",
                            format_optional_time(mandate.signed_at, "-")
                        );
                        println!(
                            "Ended:     {} ({})",
                            format_optional_time(mandate.ended_at, "-"),
                            mandate.end_reason.map_or("-", EndReason::as_str)
                        );
                    }
                }
                if mandate.cancel_at.is_some() {
                    println!(
                        "Cancel:    the payment channel is asked again from {}",
                        format_optional_time(mandate.cancel_at, "-")
                    );
                }
                let mut charged: Vec<_> = orders::of_user(&pool, mandate.user_id)
                    .await?
                    .into_iter()
                    .filter(|order| {
                        order.mandate_id == Some(mandate.id)
                            || mandate.first_order_id == Some(order.id)
                    })
                    .collect();
                charged.sort_by_key(|order| std::cmp::Reverse(order.id));
                if !charged.is_empty() {
                    println!();
                    let rows: Vec<Vec<String>> = charged
                        .iter()
                        .map(|order| {
                            vec![
                                order.id.to_string(),
                                format_time(order.created_at),
                                order.plan.clone(),
                                amount(order.amount, &order.currency),
                                order.status.as_str().to_owned(),
                            ]
                        })
                        .collect();
                    print_table(&["ORDER", "PLACED", "PLAN", "AMOUNT", "STATUS"], &rows);
                }
                Ok(())
            }
            MandatesCommand::Cancel { mandate } => {
                let mandate = find(&pool, &mandate).await?;
                if !mandate.state.is_live() {
                    bail!(
                        "mandate {} is {} already",
                        mandate.id,
                        mandate.state.as_str()
                    );
                }
                let engine = engine(&config, &pool).await?;
                let Some(ended) = engine
                    .cancel_mandate(&mandate, EndReason::Admin, Actor::Cli, None)
                    .await?
                else {
                    bail!("mandate {} ended meanwhile", mandate.id);
                };
                if ended.signed_at.is_some() {
                    engine.tell_ended_now(&ended).await;
                }
                if ended.cancel_at.is_some() {
                    println!(
                        "Cancelled mandate {} of {}. The payment channel {} did not confirm it \
                         yet: a running server asks it again until it does.",
                        ended.id,
                        account_name(&pool, ended.user_id).await?,
                        ended.channel
                    );
                } else {
                    println!(
                        "Cancelled mandate {} of {}, at the payment channel {} too. {}",
                        ended.id,
                        account_name(&pool, ended.user_id).await?,
                        ended.channel,
                        what_stays(ended.pays)
                    );
                }
                Ok(())
            }
        }
    }
    .await;
    pool.close().await;
    result
}

/// The mandate named `given`: its number in the database (`12`) or the one its channel knows
/// (`M…`).
/// What a cancelled mandate leaves, by what it paid.
fn what_stays(pays: Pays) -> &'static str {
    match pays {
        Pays::Plan => "The time already paid stays.",
        Pays::Bills => "Bills already paid stay paid; later bills are paid on their pages.",
    }
}

async fn find(pool: &db::Pool, given: &str) -> anyhow::Result<Mandate> {
    let found = match given.parse::<i64>() {
        Ok(id) => mandates::get(pool, id).await?,
        Err(_) => mandates::by_number(pool, given).await?,
    };
    found.with_context(|| format!("there is no mandate {given}"))
}

/// The payment engine of `config`, with its plugins loaded and mail set up if it is.
pub(super) async fn engine(config: &Config, pool: &db::Pool) -> anyhow::Result<Engine> {
    let products = Arc::new(config.products.clone());
    let set = if config.payments.is_empty() {
        gono_server_plugins::Set::default()
    } else {
        let host = crate::plugins::host(pool, &products, &config.quota)?;
        crate::plugins::load(&host, config).await?
    };
    let mailer: Option<Arc<dyn Mailer>> = if config.smtp.enabled {
        Some(Arc::new(
            SmtpMailer::new(&config.smtp, &config.server.base_url).context("set up mail")?,
        ))
    } else {
        None
    };
    Ok(Engine {
        db: pool.clone(),
        products,
        plugins: Arc::new(gono_server_plugins::Plugins::new(set)),
        base_url: Arc::new(config.server.base_url.clone()),
        mailer,
    })
}

/// "10.00 CNY", or "10.00 CNY → 12.00 CNY" while a higher price waits for consent.
fn price(mandate: &Mandate) -> String {
    let price = amount(mandate.price, &mandate.currency);
    match mandate.new_price {
        Some(new_price) if mandate.state == State::AwaitingConsent => {
            format!("{price} → {}", amount(new_price, &mandate.currency))
        }
        _ => price,
    }
}

/// "99.00 CNY".
fn amount(minor: i64, currency: &str) -> String {
    format!("{}.{:02} {currency}", minor / 100, minor % 100)
}

/// The account's name, or that it was deleted.
async fn account_name(pool: &db::Pool, user_id: i64) -> anyhow::Result<String> {
    if user_id < 0 {
        return Ok("(deleted)".to_owned());
    }
    Ok(users::by_id(pool, user_id)
        .await?
        .map_or_else(|| "(deleted)".to_owned(), |user| user.username.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_mandate_of_bills_keeps_no_time() {
        assert_eq!(what_stays(Pays::Plan), "The time already paid stays.");
        assert!(!what_stays(Pays::Bills).contains("time"));
        assert!(what_stays(Pays::Bills).contains("later bills are paid on their pages"));
    }
}
