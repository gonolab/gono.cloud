//! `gono-cloud orders ...`: orders of products on sale and their refunds
//! ([`gono_server_core::orders`], [`gono_server_core::refunds`]). Refunds go through the
//! payment channel of the order ([`crate::payments`]), whose plugin this command loads.

use std::{path::Path, sync::Arc};

use anyhow::bail;
use gono_server_core::{
    Config,
    audit::Actor,
    db,
    orders::{self, Order, Status},
    refunds::{self, Effect, Refusal},
    sales, users,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::{
    cli::OrdersCommand,
    payments::{Engine, RefundAsk, RefundDone, RefundError},
};

/// Runs one `orders` subcommand.
pub async fn run(config_path: &Path, command: OrdersCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let result = async {
        match command {
            OrdersCommand::List { status, limit } => {
                let status = match status.as_deref() {
                    None => None,
                    Some(text) => match Status::parse(text) {
                        Some(status) => Some(status),
                        None => bail!("--status is pending, paid, refunded or closed"),
                    },
                };
                let orders = orders::latest(&pool, status, None, limit).await?;
                if orders.is_empty() {
                    println!("No orders.");
                    return Ok(());
                }
                let mut rows = Vec::with_capacity(orders.len());
                for order in &orders {
                    rows.push(vec![
                        order.id.to_string(),
                        format_time(order.created_at),
                        account(&pool, order.user_id).await?,
                        what(order),
                        amount(order.amount, &order.currency),
                        order.status.as_str().to_owned(),
                        order.channel.clone(),
                    ]);
                }
                print_table(
                    &[
                        "ORDER", "PLACED", "ACCOUNT", "WHAT", "AMOUNT", "STATUS", "CHANNEL",
                    ],
                    &rows,
                );
                Ok(())
            }
            OrdersCommand::Show { id } => {
                let Some(order) = orders::get(&pool, id).await? else {
                    bail!("there is no order {id}");
                };
                println!("Order {}: {}", order.id, what(&order));
                println!("Account:  {}", account(&pool, order.user_id).await?);
                println!("Status:   {}", order.status.as_str());
                println!("Placed:   {}", format_time(order.created_at));
                println!("Changed:  {}", format_time(order.updated_at));
                println!(
                    "Channel:  {}{}",
                    order.channel,
                    order
                        .channel_ref
                        .as_deref()
                        .map_or(String::new(), |reference| format!(" ({reference})"))
                );
                println!("List:     {}", amount(order.list_amount, &order.currency));
                println!("Price:    {}", amount(order.price, &order.currency));
                if order.credit > 0 {
                    println!("Credit:   {}", amount(order.credit, &order.currency));
                }
                println!("Amount:   {}", amount(order.amount, &order.currency));
                if let Some(coupon) = &order.coupon {
                    println!("Coupon:   {coupon}");
                }
                println!("Ends:     {}", format_optional_time(order.ends_at, "-"));
                let refunds = refunds::of_order(&pool, id).await?;
                if !refunds.is_empty() {
                    println!();
                    let rows: Vec<Vec<String>> = refunds
                        .iter()
                        .map(|refund| {
                            vec![
                                format_time(refund.created_at),
                                amount(refund.amount, &refund.currency),
                                refund.effect.as_str().to_owned(),
                                refund.actor.clone(),
                                refund.reason.clone(),
                            ]
                        })
                        .collect();
                    print_table(&["REFUNDED", "AMOUNT", "EFFECT", "BY", "REASON"], &rows);
                }
                Ok(())
            }
            OrdersCommand::Refund {
                id,
                amount: given,
                effect,
                reason,
                record_only,
            } => {
                let Some(effect) = Effect::parse(&effect) else {
                    bail!("--effect is full, keep or shrink");
                };
                let money = match given.as_deref() {
                    None => None,
                    Some("0") => Some(0),
                    Some(text) => Some(
                        sales::parse_price(text)
                            .map_err(|err| anyhow::anyhow!("--amount {err}"))?,
                    ),
                };
                let engine = engine(&config, &pool, record_only).await?;
                let ask = RefundAsk {
                    order_id: id,
                    amount: money,
                    effect,
                    reason: &reason,
                    actor: Actor::Cli,
                    admin: None,
                    client_ip: None,
                    record_only,
                };
                match engine.refund(&ask).await? {
                    Ok(RefundDone::Recorded(refund)) => {
                        let through = refund
                            .channel_ref
                            .as_deref()
                            .map_or(String::new(), |reference| {
                                format!(" through the payment channel ({reference})")
                            });
                        println!(
                            "Refunded {} of order {id}{through} ({}); it took back {} seconds.",
                            amount(refund.amount, &refund.currency),
                            effect.as_str(),
                            refund.secs
                        );
                        if refund.channel_ref.is_none() {
                            println!(
                                "Recorded only: give the money back through the payment \
                                 channel or by hand."
                            );
                        }
                        Ok(())
                    }
                    Ok(RefundDone::Pending(asked)) => {
                        println!(
                            "Asked the payment channel {} for a refund of {} of order {id} \
                             (refund {}). It is recorded once the channel confirms it; a running \
                             server asks the channel until it does.",
                            asked.channel,
                            amount(asked.amount, &asked.currency),
                            asked.number
                        );
                        Ok(())
                    }
                    Err(RefundError::Refused(refused)) => match refused {
                        Refusal::NotFound => bail!("there is no order {id}"),
                        Refusal::NotPaid => bail!("order {id} is not paid"),
                        Refusal::Amount => bail!(
                            "the amount must be more than 0 and at most what the payment has \
                             left; only a full refund may be 0"
                        ),
                        Refusal::CannotShrink => {
                            bail!("add-on seats and codes are refunded in full or kept, not shrunk")
                        }
                        Refusal::UpgradeFirst(upgrade) => {
                            bail!("order {upgrade} upgraded this order's time: refund it first")
                        }
                        Refusal::TooLong => bail!("the reason is longer than 255 bytes"),
                    },
                    Err(RefundError::NoChannel(channel)) => bail!(
                        "order {id} was paid through {channel}, which is not configured: give the \
                         money back there and run this again with --record-only"
                    ),
                    Err(RefundError::UnderWay) => bail!(
                        "a refund of order {id} is under way at the payment channel: wait until it \
                         is confirmed"
                    ),
                    Err(RefundError::Channel(message)) => {
                        bail!("the payment channel refused the refund: {message}")
                    }
                }
            }
        }
    }
    .await;
    pool.close().await;
    result
}

/// The payment engine of `config`, with its plugins loaded unless only recording.
async fn engine(config: &Config, pool: &db::Pool, record_only: bool) -> anyhow::Result<Engine> {
    let products = Arc::new(config.products.clone());
    let set = if record_only || config.payments.is_empty() {
        gono_server_plugins::Set::default()
    } else {
        let host = crate::plugins::host(pool, &products, &config.quota)?;
        crate::plugins::load(&host, config).await?
    };
    Ok(Engine {
        db: pool.clone(),
        products,
        plugins: Arc::new(gono_server_plugins::Plugins::new(set)),
        base_url: Arc::new(config.server.base_url.clone()),
        mailer: None,
    })
}

/// "example-app year", "example-app 2 seats", "example-app 5 codes of year".
fn what(order: &Order) -> String {
    match order.kind {
        orders::Kind::Plan => format!("{} {}", order.product, order.plan),
        orders::Kind::Upgrade => format!("{} upgrade to {}", order.product, order.plan),
        orders::Kind::Seats => format!("{} {} seats", order.product, order.quantity),
        orders::Kind::Codes => format!(
            "{} {} codes of {}",
            order.product, order.quantity, order.plan
        ),
    }
}

/// "99.00 CNY".
fn amount(minor: i64, currency: &str) -> String {
    format!("{}.{:02} {currency}", minor / 100, minor % 100)
}

/// The account's name, or that it was deleted.
async fn account(pool: &db::Pool, user_id: i64) -> anyhow::Result<String> {
    if user_id < 0 {
        return Ok("(deleted)".to_owned());
    }
    Ok(users::by_id(pool, user_id)
        .await?
        .map_or_else(|| "(deleted)".to_owned(), |user| user.username.to_string()))
}
