//! `gono-cloud org ...`: organizations ([`gono_server_core::organizations`], design D16, D24,
//! D26, D41). An operator lists and shows them, lists the seats an account held
//! (`org history`), creates one with its payer, renames it, changes its
//! payer, removes members, assigns and takes back seats, sets its billing account (currency,
//! postpaid monthly bills with a cap) and dissolves it. Every change is audited by the command
//! line.
//!
//! What the organization buys belongs to its holder account, which `org show` names: plans are
//! granted to it with `gono-cloud user entitlement <holder> --product <slug> --grant <plan>`.

use std::path::Path;

use anyhow::{Context, bail};
use gono_server_core::{
    Username,
    audit::Actor,
    bills, credits, db,
    organizations::{self, Organization, Refusal, SeatPeriod},
    sales, users,
};

use super::{
    open_database,
    output::{format_time, print_table},
};
use crate::cli::OrgCommand;

/// Runs one `org` subcommand.
pub async fn run(config_path: &Path, command: OrgCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let by = credits::By::from(Actor::Cli);
    let now = db::unix_now();
    let result = async {
        match command {
            OrgCommand::List => {
                let list = organizations::list(&pool).await?;
                if list.is_empty() {
                    println!("No organizations.");
                    return Ok(());
                }
                let mut rows = Vec::with_capacity(list.len());
                for (organization, members) in &list {
                    rows.push(vec![
                        organization.id.to_string(),
                        organization.name.clone(),
                        account_name(&pool, organization.payer_id).await?,
                        members.to_string(),
                        format_time(organization.created_at),
                    ]);
                }
                print_table(&["ORG", "NAME", "PAYER", "MEMBERS", "CREATED"], &rows);
                Ok(())
            }
            OrgCommand::Show { org } => {
                let organization = find(&pool, &org).await?;
                show(&pool, &config.products, &organization, now).await
            }
            OrgCommand::History { username } => {
                let user_id = account(&pool, &username).await?;
                let periods = organizations::seat_history_of(&pool, user_id, i64::MAX).await?;
                if periods.is_empty() {
                    println!("{username} held no seat of an organization.");
                    return Ok(());
                }
                print_history(&["ORG", "NAME"], &periods, |period| {
                    vec![period.org_id.to_string(), period.org_name.clone()]
                });
                Ok(())
            }
            OrgCommand::Create { name, payer } => {
                let payer = account(&pool, &payer).await?;
                let organization =
                    refused(organizations::create(&pool, &name, payer, &by, now).await?)?;
                println!(
                    "Created organization {} ({}); its holder account is {}.",
                    organization.id,
                    organization.name,
                    account_name(&pool, organization.holder_id).await?
                );
                Ok(())
            }
            OrgCommand::Rename { org, name } => {
                let organization = find(&pool, &org).await?;
                let renamed =
                    refused(organizations::rename(&pool, organization.id, &name, &by, now).await?)?;
                println!("Organization {} is now {}.", renamed.id, renamed.name);
                Ok(())
            }
            OrgCommand::SetPayer { org, username } => {
                let organization = find(&pool, &org).await?;
                let payer = account(&pool, &username).await?;
                let handed = refused(
                    organizations::set_payer(&pool, organization.id, payer, &by, now).await?,
                )?;
                println!("{username} pays for {} now.", organization.name);
                if !handed.ended.is_empty() {
                    println!(
                        "{} mandate(s) of the payer before ended; the new payer signs again.",
                        handed.ended.len()
                    );
                    // The payer before is told by mail.
                    super::mandates::engine(&config, &pool)
                        .await?
                        .tell_handed_over(&handed, true)
                        .await;
                }
                Ok(())
            }
            OrgCommand::Remove { org, username } => {
                let organization = find(&pool, &org).await?;
                let member = account(&pool, &username).await?;
                refused(
                    organizations::leave(&pool, organization.id, member, &by, true, now).await?,
                )?;
                println!("Removed {username} from {}.", organization.name);
                Ok(())
            }
            OrgCommand::Assign {
                org,
                username,
                product,
            } => {
                let organization = find(&pool, &org).await?;
                let member = account(&pool, &username).await?;
                refused(
                    organizations::assign(
                        &pool,
                        &config.products,
                        organization.id,
                        &product,
                        member,
                        &by,
                        now,
                    )
                    .await?,
                )?;
                println!(
                    "{username} has a seat of {product} of {}.",
                    organization.name
                );
                Ok(())
            }
            OrgCommand::Unassign {
                org,
                username,
                product,
            } => {
                let organization = find(&pool, &org).await?;
                let member = account(&pool, &username).await?;
                if !organizations::unassign(&pool, organization.id, &product, member, &by, now)
                    .await?
                {
                    bail!(
                        "{username} has no seat of {product} of {}",
                        organization.name
                    );
                }
                println!("Took back the seat of {product} from {username}.");
                Ok(())
            }
            OrgCommand::Billing {
                org,
                product,
                currency,
                postpaid,
                cap,
            } => {
                let organization = find(&pool, &org).await?;
                billing(
                    &pool,
                    metered_product(&config.products, product.as_deref())?,
                    &organization,
                    currency.as_deref(),
                    postpaid.as_deref(),
                    cap.as_deref(),
                    now,
                )
                .await
            }
            OrgCommand::Dissolve { org, yes } => {
                let organization = find(&pool, &org).await?;
                if !yes {
                    bail!(
                        "dissolving {} ends its time without a refund; add --yes to confirm",
                        organization.name
                    );
                }
                refused(organizations::dissolve(&pool, organization.id, &by, now).await?)?;
                println!("Dissolved {}.", organization.name);
                Ok(())
            }
        }
    }
    .await;
    pool.close().await;
    result
}

/// The organization `text` names: its number, or its exact name.
async fn find(pool: &db::Pool, text: &str) -> anyhow::Result<Organization> {
    if let Ok(id) = text.trim().parse::<i64>()
        && let Some(organization) = organizations::get(pool, id).await?
    {
        return Ok(organization);
    }
    let mut named: Vec<Organization> = organizations::list(pool)
        .await?
        .into_iter()
        .map(|(organization, _)| organization)
        .filter(|organization| organization.name == text.trim())
        .collect();
    match named.len() {
        0 => bail!("there is no organization {text}"),
        1 => Ok(named.remove(0)),
        _ => bail!("several organizations are named {text}: name it by its number (org list)"),
    }
}

/// The id of account `name`.
async fn account(pool: &db::Pool, name: &Username) -> anyhow::Result<i64> {
    match users::find(pool, name).await? {
        Some(user) => Ok(user.id),
        None => bail!("there is no account {name}"),
    }
}

/// The username of account `user_id`, or "(deleted)".
async fn account_name(pool: &db::Pool, user_id: i64) -> anyhow::Result<String> {
    Ok(users::by_id(pool, user_id)
        .await?
        .map_or_else(|| "(deleted)".to_owned(), |user| user.username.to_string()))
}

/// `done`, or an error that says why it was refused.
fn refused<T>(done: Result<T, Refusal>) -> anyhow::Result<T> {
    done.map_err(|refusal| {
        anyhow::anyhow!(match refusal {
            Refusal::InOrganization => "the account belongs to an organization already",
            Refusal::NotMember => "the account is not a member of the organization",
            Refusal::Payer => "the payer cannot leave: change the payer or dissolve it",
            Refusal::UnknownCode | Refusal::Expired | Refusal::Used => "no such invitation",
            Refusal::TooManyInvitations => "too many invitations wait",
            Refusal::NotForOrganizations => {
                "the product is not sold to organizations (organizations = true)"
            }
            Refusal::NotHeld => "the organization holds no running entitlement of the product",
            Refusal::NoSeat => "every seat is assigned",
            Refusal::Assigned => "the member has a seat of the product already",
            Refusal::UnpaidBill => "a bill of the organization is to be paid first",
            Refusal::Holder => "the account holds what an organization buys",
            Refusal::Name => "the name must have 1 to 64 characters, no control characters",
        })
    })
}

/// `org show`.
async fn show(
    pool: &db::Pool,
    products: &gono_server_core::products::Products,
    organization: &Organization,
    now: i64,
) -> anyhow::Result<()> {
    println!("Organization {}: {}", organization.id, organization.name);
    println!(
        "Payer:     {}",
        account_name(pool, organization.payer_id).await?
    );
    println!(
        "Holder:    {}",
        account_name(pool, organization.holder_id).await?
    );
    println!("Created:   {}", format_time(organization.created_at));
    let accounts = credits::of_user(pool, organization.holder_id).await?;
    if accounts.is_empty() {
        println!("Billing:   none");
    }
    for account in accounts {
        println!(
            "Billing:   {}: {} {}{}{}",
            account.product,
            account.currency,
            if account.postpaid {
                "postpaid"
            } else {
                "prepaid"
            },
            account
                .cap
                .filter(|_| account.postpaid)
                .map_or(String::new(), |cap| format!(
                    ", cap {} a month",
                    sales::decimal(cap)
                )),
            account
                .limited
                .map_or(String::new(), |(_, limit)| format!(", limited ({limit:?})")),
        );
    }
    let assignments = organizations::assignments(pool, organization.id).await?;
    let members = organizations::members(pool, organization.id).await?;
    println!();
    let rows: Vec<Vec<String>> = members
        .iter()
        .map(|member| {
            let seats: Vec<&str> = assignments
                .iter()
                .filter(|assignment| assignment.user_id == member.user_id)
                .map(|assignment| assignment.product.as_str())
                .collect();
            vec![
                member.username.clone(),
                format_time(member.joined_at),
                if member.user_id == organization.payer_id {
                    "payer".to_owned()
                } else {
                    String::new()
                },
                seats.join(", "),
            ]
        })
        .collect();
    print_table(&["MEMBER", "JOINED", "ROLE", "SEATS"], &rows);
    let holdings = organizations::holdings(pool, products, organization, now).await?;
    if !holdings.is_empty() {
        println!();
        let rows: Vec<Vec<String>> = holdings
            .iter()
            .map(|holding| {
                let entitlement = &holding.entitlement;
                vec![
                    entitlement.product.clone(),
                    format!("{} {}", entitlement.plan, entitlement.tier),
                    format_time(entitlement.paid_until),
                    format!("{} of {}", holding.assigned, entitlement.seats),
                ]
            })
            .collect();
        print_table(&["PRODUCT", "PLAN", "PAID UNTIL", "SEATS"], &rows);
    }
    let history = organizations::seat_history(pool, organization.id, 24).await?;
    if !history.is_empty() {
        println!();
        print_history(&["MEMBER"], &history, |period| {
            vec![period.username.clone()]
        });
    }
    let bills = bills::of_user(pool, organization.holder_id, None, 12).await?;
    if !bills.is_empty() {
        println!();
        let rows: Vec<Vec<String>> = bills
            .iter()
            .map(|bill| {
                vec![
                    bill.number.clone(),
                    bill.product.clone(),
                    format_time(bill.period_start),
                    format!("{} {}", sales::decimal(bill.amount), bill.currency),
                    bill.state.as_str().to_owned(),
                ]
            })
            .collect();
        print_table(&["BILL", "PRODUCT", "FROM", "AMOUNT", "STATE"], &rows);
    }
    Ok(())
}

/// Prints periods of seats: the columns `first` of each, then its product and tier, when it
/// started and ended, and why.
fn print_history(
    first: &[&str],
    periods: &[SeatPeriod],
    columns: impl Fn(&SeatPeriod) -> Vec<String>,
) {
    let mut header = first.to_vec();
    header.extend(["PRODUCT", "TIER", "FROM", "UNTIL", "ENDED"]);
    let rows: Vec<Vec<String>> = periods
        .iter()
        .map(|period| {
            let mut row = columns(period);
            let (until, why) = match period.ended {
                Some((at, end)) => (format_time(at), end.as_str()),
                None => ("-".to_owned(), "-"),
            };
            row.extend([
                period.product.clone(),
                period.tier.clone(),
                format_time(period.started_at),
                until,
                why.to_owned(),
            ]);
            row
        })
        .collect();
    print_table(&header, &rows);
}

/// The product with meters `slug` names, or the only one; `org billing --product`.
fn metered_product<'a>(
    products: &'a gono_server_core::products::Products,
    slug: Option<&str>,
) -> anyhow::Result<&'a gono_server_core::products::Product> {
    match slug {
        Some(slug) => products
            .metered()
            .find(|product| product.slug == slug)
            .with_context(|| format!("{slug} is not a product with meters")),
        None => {
            let mut metered = products.metered();
            let first = metered.next().context("no product has meters")?;
            if metered.next().is_some() {
                bail!("several products have meters: name one with --product");
            }
            Ok(first)
        }
    }
}

/// `org billing`: changes the organization's billing account of `product`.
async fn billing(
    pool: &db::Pool,
    product: &gono_server_core::products::Product,
    organization: &Organization,
    currency: Option<&str>,
    postpaid: Option<&str>,
    cap: Option<&str>,
    now: i64,
) -> anyhow::Result<()> {
    let holder = organization.holder_id;
    if currency.is_none() && postpaid.is_none() && cap.is_none() {
        bail!("say what changes: --currency, --postpaid or --cap");
    }
    let slug = product.slug.as_str();
    if let Some(currency) = currency {
        let sold = product
            .sale
            .as_ref()
            .is_some_and(|sale| sale.currencies().any(|code| code == currency));
        if !sold {
            bail!("{slug} is not sold in {currency}");
        }
        credits::set_currency(pool, holder, slug, currency, Actor::Cli.into(), now)
            .await?
            .map_err(|refused| anyhow::anyhow!("cannot set the currency: {refused:?}"))?;
        println!("{} is billed for {slug} in {currency}.", organization.name);
    }
    if postpaid.is_some() || cap.is_some() {
        let account = credits::get(pool, holder, slug)
            .await?
            .context("the organization has no billing account: set --currency first")?;
        let postpaid = match postpaid {
            None => account.postpaid,
            Some("on") => true,
            Some("off") => false,
            Some(other) => bail!("--postpaid is on or off, got {other}"),
        };
        let cap = match cap {
            None => account.cap,
            Some("none") => None,
            Some(text) => {
                Some(sales::parse_price(text).map_err(|err| anyhow::anyhow!("--cap {err}"))?)
            }
        };
        credits::set_postpaid(pool, holder, slug, postpaid, cap, Actor::Cli.into(), now)
            .await?
            .map_err(|refused| anyhow::anyhow!("cannot change postpaid billing: {refused:?}"))?;
        println!(
            "{} is {} for {slug}{}.",
            organization.name,
            if postpaid { "postpaid" } else { "prepaid" },
            cap.map_or(String::new(), |cap| format!(
                ", up to {} a month",
                sales::decimal(cap)
            ))
        );
    }
    Ok(())
}
