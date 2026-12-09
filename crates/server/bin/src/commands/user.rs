//! `gono-cloud user ...`: account management.

use std::path::Path;

use anyhow::{Context, bail};
use gono_server_core::{
    audit::Actor,
    bills, credits, db,
    entitlements::{self, NewGrant, Source},
    identities::{self, How, Unbound, Which},
    password,
    services::Service,
    storage::DataLayout,
    two_factor::{self, TurnedOff},
    users::{self, CreatedVia, NewUser},
    web_sessions,
};

use super::{
    open_database,
    output::{format_optional_time, format_time, print_table},
};
use crate::{
    cli::{ServiceList, UserCommand},
    password_input,
};

/// Runs one `user` subcommand.
pub async fn run(config_path: &Path, command: UserCommand) -> anyhow::Result<()> {
    let (config, pool) = open_database(config_path).await?;
    let layout = DataLayout::new(&config.storage.data_dir);
    let result = match command {
        UserCommand::Add {
            username,
            display_name,
            admin,
            password,
        } => {
            let display_name = users::display_name_or_default(display_name.as_deref(), &username)?;
            if users::find(&pool, &username).await?.is_some() {
                // Checked again by the insert; this only avoids prompting for nothing.
                return Err(gono_server_core::Error::UserExists(username).into());
            }
            let hash = read_password_hash(password, &username).await?;
            let id = users::create_via(
                &pool,
                &NewUser {
                    username: &username,
                    display_name: &display_name,
                    password_hash: &hash,
                    is_admin: admin,
                    services: gono_server_core::services::Services::NONE,
                },
                CreatedVia::Cli,
                |id| layout.create_user(id),
            )
            .await?;
            println!("Created user {username} (id {id}).");
            println!(
                "Create an app password for a device with `gono-cloud app-password add {username} --label <NAME>`."
            );
            Ok(())
        }
        UserCommand::List => {
            let rows: Vec<Vec<String>> = users::list(&pool)
                .await?
                .into_iter()
                .map(|user| {
                    vec![
                        user.id.to_string(),
                        user.username.to_string(),
                        user.display_name,
                        yes_no(user.is_admin),
                        yes_no(user.enabled),
                        user.services.to_string(),
                        format_time(user.created_at),
                    ]
                })
                .collect();
            print_table(
                &[
                    "ID",
                    "USERNAME",
                    "DISPLAY NAME",
                    "ADMIN",
                    "ENABLED",
                    "SERVICES",
                    "CREATED",
                ],
                &rows,
            );
            Ok(())
        }
        UserCommand::Delete { username } => {
            let user = users::delete(&pool, &username, Actor::Cli, None).await?;
            println!("Deleted user {username} with its app passwords and metadata.");
            match layout.retire_user(user.id, username.as_str(), db::unix_now()) {
                Ok(Some(target)) => println!(
                    "Moved the user's files to {}; the server erases them after \
                     storage.deleted_retention_days.",
                    target.display()
                ),
                Ok(None) => {}
                Err(err) => {
                    // The account is gone either way. The leftover directory blocks the id from
                    // being reused for a new account until it is moved away.
                    eprintln!(
                        "warning: could not move the user's files to {}: {err:#}",
                        layout.deleted_root().display()
                    );
                }
            }
            Ok(())
        }
        UserCommand::SetPassword { username, password } => {
            let user = users::get(&pool, &username).await?;
            let hash = read_password_hash(password, &username).await?;
            users::set_password_hash(&pool, &username, &hash, Actor::Cli).await?;
            let ended = web_sessions::delete_for_user(&pool, user.id, None).await?;
            println!("Changed the web login password of {username}.");
            if ended > 0 {
                println!("Signed {username} out of {ended} browser session(s).");
            }
            Ok(())
        }
        UserCommand::Enable { username } => {
            users::set_enabled(&pool, &username, true).await?;
            println!("Enabled user {username}.");
            Ok(())
        }
        UserCommand::Promote { username } => {
            users::set_admin(&pool, &username, true).await?;
            println!("{username} is now an admin and can use the web admin UI.");
            Ok(())
        }
        UserCommand::Demote { username } => {
            users::set_admin(&pool, &username, false).await?;
            println!("{username} is no longer an admin.");
            Ok(())
        }
        UserCommand::ResetTwoFactor { username } => {
            let user = users::get(&pool, &username).await?;
            if two_factor::disable(&pool, user.id, TurnedOff::Cli, None, db::unix_now()).await? {
                if config.connect.require_two_factor {
                    println!(
                        "Reset the two-step verification of {username}. A running server ends \
                         the remote access of its devices within seconds."
                    );
                } else {
                    println!(
                        "Reset the two-step verification of {username}. Its devices keep remote \
                         access, since connect.require_two_factor is false."
                    );
                }
            } else {
                println!("{username} has no two-step verification.");
            }
            Ok(())
        }
        UserCommand::Entitlement {
            username,
            product,
            grant,
            seats,
        } => entitlement(&pool, &config, &username, &product, grant, seats).await,
        UserCommand::SetDisplayName {
            username,
            display_name,
        } => {
            let stored = users::set_display_name(&pool, &username, &display_name).await?;
            println!("Changed the display name of {username} to \"{stored}\".");
            Ok(())
        }
        UserCommand::Services {
            username,
            enable,
            disable,
        } => services(&pool, &username, enable, disable).await,
        UserCommand::Billing { username } => billing(&pool, &username).await,
        UserCommand::Identities { username } => {
            let user = users::get(&pool, &username).await?;
            let rows: Vec<Vec<String>> = identities::list(&pool, user.id)
                .await?
                .into_iter()
                .map(|identity| {
                    vec![
                        identity.provider.as_str().to_owned(),
                        identity.realm,
                        identity.label,
                        format_time(identity.created_at),
                        format_time(identity.last_seen_at),
                    ]
                })
                .collect();
            if rows.is_empty() {
                println!("{username} has no third-party identities.");
            } else {
                print_table(&["PROVIDER", "REALM", "LABEL", "BOUND", "LAST USED"], &rows);
            }
            if !user.has_password {
                println!("{username} has no web login password.");
            }
            Ok(())
        }
        UserCommand::Unlink { username, provider } => {
            let user = users::get(&pool, &username).await?;
            let bound: Vec<_> = identities::list(&pool, user.id)
                .await?
                .into_iter()
                .filter(|identity| identity.provider == provider)
                .collect();
            if bound.is_empty() {
                println!("{username} has no {} identity.", provider.as_str());
            }
            for identity in bound {
                match identities::unbind(
                    &pool,
                    user.id,
                    Which::Id(identity.id),
                    How::Cli,
                    Actor::Cli,
                    None,
                    db::unix_now(),
                )
                .await?
                {
                    Unbound::Done(identity) => println!(
                        "Unbound the {} identity of {username} ({}).",
                        identity.provider.as_str(),
                        identity.realm
                    ),
                    Unbound::NotBound => {}
                    Unbound::LastSignIn => anyhow::bail!(
                        "this {} identity is the only way {username} signs in; set a web login \
                         password first with `gono-cloud user set-password {username}`",
                        provider.as_str()
                    ),
                }
            }
            Ok(())
        }
        UserCommand::Disable { username } => {
            let user = users::get(&pool, &username).await?;
            users::set_enabled(&pool, &username, false).await?;
            web_sessions::delete_for_user(&pool, user.id, None).await?;
            println!(
                "Disabled user {username}; their app passwords and browser sessions stop working \
                 too."
            );
            Ok(())
        }
    };
    pool.close().await;
    result
}

/// Reads a new web login password (prompt or stdin) and hashes it off the async runtime.
async fn read_password_hash(
    source: crate::cli::PasswordSource,
    username: &gono_server_core::Username,
) -> anyhow::Result<String> {
    let username = username.clone();
    let password =
        tokio::task::spawn_blocking(move || password_input::read_new_password(source, &username))
            .await??;
    tokio::task::spawn_blocking(move || password::hash(&password))
        .await?
        .context("hash the password")
}

/// `user billing`: the billing accounts of `username`, by product, with the bills it is to pay.
async fn billing(pool: &db::Pool, username: &gono_server_core::Username) -> anyhow::Result<()> {
    let user = users::get(pool, username).await?;
    let accounts = credits::of_user(pool, user.id).await?;
    if accounts.is_empty() {
        println!("{username} has no billing account.");
        return Ok(());
    }
    let unpaid = bills::unpaid(pool, user.id).await?;
    let rows: Vec<Vec<String>> = accounts
        .iter()
        .map(|account| {
            let bills: Vec<&bills::Bill> = unpaid
                .iter()
                .filter(|bill| bill.product == account.product)
                .collect();
            vec![
                account.product.clone(),
                account.currency.clone(),
                gono_server_core::sales::decimal(account.balance),
                if account.postpaid {
                    "postpaid".to_owned()
                } else {
                    "prepaid".to_owned()
                },
                account
                    .cap
                    .filter(|_| account.postpaid)
                    .map_or_else(|| "-".to_owned(), gono_server_core::sales::decimal),
                account.limited.map_or_else(
                    || "-".to_owned(),
                    |(since, limit)| format!("{} since {}", limit.as_str(), format_time(since)),
                ),
                if bills.is_empty() {
                    "-".to_owned()
                } else {
                    bills
                        .iter()
                        .map(|bill| {
                            format!(
                                "{} {} ({})",
                                bill.number,
                                gono_server_core::sales::decimal(bill.amount),
                                bill.state.as_str()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            ]
        })
        .collect();
    print_table(
        &[
            "PRODUCT", "CURRENCY", "CREDITS", "TERMS", "CAP", "LIMITED", "TO PAY",
        ],
        &rows,
    );
    Ok(())
}

fn yes_no(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}

/// `user services`: prints the services of `username`, or turns some on and others off.
/// `user entitlement`: grants or sets seats first, then shows the entitlement, the product's
/// devices and the grants.
async fn entitlement(
    pool: &db::Pool,
    config: &gono_server_core::Config,
    username: &gono_server_core::Username,
    product: &str,
    grant: Option<String>,
    seats: Option<i64>,
) -> anyhow::Result<()> {
    let user = users::get(pool, username).await?;
    let Some(known) = config.products.find(product) else {
        let known: Vec<&str> = config
            .products
            .iter()
            .map(|product| product.slug.as_str())
            .collect();
        if known.is_empty() {
            bail!("the server does not know the product {product:?}: [products] names none");
        }
        bail!(
            "the server does not know the product {product:?}; it knows {}",
            known.join(", ")
        );
    };
    let now = db::unix_now();
    if let Some(grant) = grant {
        // Trials are started, and credits bought: neither is granted as time.
        let grantable = |plan: &&gono_server_core::products::Plan| !plan.trial && !plan.credits;
        let Some(plan) = known.plan(&grant).filter(grantable) else {
            let plans: Vec<&str> = known
                .plans
                .iter()
                .filter(grantable)
                .map(|plan| plan.id.as_str())
                .collect();
            if plans.is_empty() {
                bail!("{product} has no plans: [products.{product}.plans] names none");
            }
            bail!(
                "{product} has no plan {grant:?}; its plans are {}",
                plans.join(", ")
            );
        };
        // The product's plugin adjusts the grant as it would on the server.
        let products = crate::plugins::products_with_hooks(config, pool).await?;
        let (entitlement, grant) = entitlements::grant(
            pool,
            &products,
            user.id,
            &NewGrant::of(known, plan, Source::Admin, Actor::Cli),
            now,
        )
        .await?;
        println!(
            "Granted {username} the plan {} ({}) of {product} from {}: paid up until {}.",
            plan.id,
            plan.tier,
            format_time(grant.starts_at),
            format_time(entitlement.paid_until)
        );
    }
    if let Some(seats) = seats {
        if entitlements::set_seats(
            pool,
            &config.products,
            user.id,
            product,
            seats,
            Actor::Cli,
            now,
        )
        .await?
        .is_none()
        {
            bail!("{username} has no entitlement to {product}: grant one first");
        }
        println!("{username} has {seats} seats of {product} now.");
    }
    let view = entitlements::product_view(pool, &config.products, user.id, product, now).await?;
    let Some(entitlement) = &view.entitlement else {
        println!("{username} has no entitlement to {product}.");
        return Ok(());
    };
    let grace = config
        .licence
        .as_ref()
        .map_or(0, gono_server_core::config::LicenceConfig::grace_secs);
    let state = if entitlement.perpetual {
        if now < entitlement.updates_end() {
            "perpetual licence, updates run"
        } else {
            "perpetual licence, updates ended"
        }
    } else if entitlement.is_active(now, grace) {
        "active"
    } else {
        "lapsed"
    };
    println!("Product:    {product}");
    println!("Plan:       {}", entitlement.plan);
    println!("Tier:       {}", entitlement.tier);
    println!(
        "Paid until: {} ({state})",
        format_time(entitlement.paid_until)
    );
    if let Some(updates) = entitlement.updates_until {
        println!("Updates:    until {}", format_time(updates));
    }
    println!(
        "Seats:      {} of {} taken",
        view.seats_taken, view.seats_limit
    );
    if !entitlement.services.is_none() {
        let services: Vec<&str> = entitlement
            .services
            .enabled()
            .map(|service| service.as_str())
            .collect();
        println!("Services:   {} (granted now)", services.join(", "));
    }
    println!("Account ID: {} (in its licences)", entitlement.account_ref);
    println!();
    if view.devices.is_empty() {
        println!("No device of {product} is registered.");
    } else {
        let rows: Vec<Vec<String>> = view
            .devices
            .iter()
            .map(|entry| {
                vec![
                    entry.device.endpoint_id.short(),
                    entry.device.name.clone(),
                    entry.device.platform.clone(),
                    format_optional_time(entry.licensed_until, "-"),
                    format_optional_time(entry.device.last_seen_at, "never"),
                ]
            })
            .collect();
        print_table(
            &["DEVICE", "NAME", "PLATFORM", "LICENSED UNTIL", "LAST SEEN"],
            &rows,
        );
    }
    println!();
    let rows: Vec<Vec<String>> = entitlements::grants(pool, user.id, product)
        .await?
        .into_iter()
        .map(|grant| {
            vec![
                format_time(grant.granted_at),
                grant.plan,
                format_time(grant.starts_at),
                format_time(grant.ends_at),
                if grant.source_ref.is_empty() {
                    grant.source
                } else {
                    format!("{} {}", grant.source, grant.source_ref)
                },
                grant.actor,
            ]
        })
        .collect();
    print_table(&["GRANTED", "PLAN", "FROM", "UNTIL", "SOURCE", "BY"], &rows);
    Ok(())
}

async fn services(
    pool: &db::Pool,
    username: &gono_server_core::Username,
    enable: Option<ServiceList>,
    disable: Option<ServiceList>,
) -> anyhow::Result<()> {
    let user = users::get(pool, username).await?;
    // The switches, not what entitlements or metered usage grant beside them.
    let switches = users::switches(pool, user.id)
        .await?
        .unwrap_or(user.services);
    let (enable, disable) = (
        enable.map(|list| list.0).unwrap_or_default(),
        disable.map(|list| list.0).unwrap_or_default(),
    );
    let services = if enable.is_empty() && disable.is_empty() {
        switches
    } else {
        // --disable applies after --enable, so `--enable all --disable s3` means all but S3.
        let mut services = switches;
        for service in enable {
            services = services.with(service, true);
        }
        for service in disable {
            services = services.with(service, false);
        }
        users::set_services(pool, username, services).await?
    };
    let grants = gono_server_core::service_grants::of_user(pool, user.id).await?;
    let rows: Vec<Vec<String>> = Service::ALL
        .into_iter()
        .map(|service| {
            let granted: Vec<String> = grants
                .iter()
                .filter(|grant| grant.service == service)
                .map(|grant| {
                    format!(
                        "{} ({}) until {}",
                        grant.product,
                        grant.tier,
                        format_time(grant.ends_at)
                    )
                })
                .collect();
            vec![
                service.to_string(),
                on_off(services.has(service)),
                if granted.is_empty() {
                    "-".to_owned()
                } else {
                    granted.join(", ")
                },
            ]
        })
        .collect();
    print_table(&["SERVICE", username.as_str(), "GRANTED BY"], &rows);
    Ok(())
}

fn on_off(on: bool) -> String {
    if on { "on" } else { "off" }.to_owned()
}
