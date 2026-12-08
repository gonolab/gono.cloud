//! `gono-cloud orders ...`: orders of products on sale and their refunds
//! ([`gono_server_core::orders`], [`gono_server_core::refunds`]).

use std::path::Path;

use anyhow::bail;
use gono_server_core::{
    audit::Actor,
    db,
    orders::{self, Order, Status},
    refunds::{self, Effect, NewRefund, Refusal},
    sales, users,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::cli::OrdersCommand;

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
            } => {
                let Some(effect) = Effect::parse(&effect) else {
                    bail!("--effect is full, keep or shrink");
                };
                let Some(order) = orders::get(&pool, id).await? else {
                    bail!("there is no order {id}");
                };
                let money = match given.as_deref() {
                    None => {
                        let refunded: i64 = refunds::of_order(&pool, id)
                            .await?
                            .iter()
                            .map(|refund| refund.amount)
                            .sum();
                        order.amount - refunded
                    }
                    Some("0") => 0,
                    Some(text) => {
                        sales::parse_price(text).map_err(|err| anyhow::anyhow!("--amount {err}"))?
                    }
                };
                let refund = refunds::refund(
                    &pool,
                    &config.products,
                    &NewRefund {
                        order_id: id,
                        amount: money,
                        effect,
                        reason: &reason,
                        actor: Actor::Cli,
                        channel_ref: None,
                        client_ip: None,
                    },
                    db::unix_now(),
                )
                .await?;
                match refund {
                    Ok(refund) => {
                        println!(
                            "Recorded a refund of {} for order {id} ({}); it took back {} \
                             seconds. Give the money back through the payment channel or by \
                             hand.",
                            amount(refund.amount, &refund.currency),
                            effect.as_str(),
                            refund.secs
                        );
                        Ok(())
                    }
                    Err(Refusal::NotFound) => bail!("there is no order {id}"),
                    Err(Refusal::NotPaid) => bail!("order {id} is not paid"),
                    Err(Refusal::Amount) => bail!(
                        "the amount must be more than 0 and at most what the payment has left; \
                         only a full refund may be 0"
                    ),
                    Err(Refusal::CannotShrink) => {
                        bail!("add-on seats and codes are refunded in full or kept, not shrunk")
                    }
                    Err(Refusal::UpgradeFirst(upgrade)) => {
                        bail!("order {upgrade} upgraded this order's time: refund it first")
                    }
                    Err(Refusal::TooLong) => bail!("the reason is longer than 255 bytes"),
                }
            }
        }
    }
    .await;
    pool.close().await;
    result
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
