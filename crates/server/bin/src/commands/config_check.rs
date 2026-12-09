//! `gono-cloud config check`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use gono_server_core::{
    Config,
    config::{DbConfig, RelayConfig, S3Config, SmtpConfig, WeChatConfig},
    db::{self, Backend, OpenMode},
    declared,
};

use gono_server_plugins::World;

use super::{load_config, refuse_root_on_foreign_install};

/// Validates the config file and prints the effective settings, with relative paths resolved.
/// Loads every plugin, as `serve` would. With `database`, checks the database against the
/// configuration as well ([`check_database`]).
pub async fn run(config_path: &Path, database: bool) -> anyhow::Result<()> {
    let config = load_config(config_path)?;

    let proxies = if config.server.trusted_proxies.is_empty() {
        "(none)".to_owned()
    } else {
        config
            .server
            .trusted_proxies
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let log_file = config
        .logging
        .file
        .as_ref()
        .map_or_else(|| "(stdout)".to_owned(), |file| file.display().to_string());

    println!("Configuration OK: {}", config_path.display());
    println!();
    let mut settings = vec![
        ("server.bind", config.server.bind.to_string()),
        ("server.base_url", config.server.base_url.to_string()),
        ("server.trusted_proxies", proxies),
        (
            "storage.data_dir",
            config.storage.data_dir.display().to_string(),
        ),
    ];
    settings.extend(db_settings(&config.db));
    settings.extend([
        (
            "quota.default",
            config.quota.default.map_or_else(
                || "(none: unlimited without a tier's quota)".to_owned(),
                gono_server_core::products::format_size,
            ),
        ),
        ("quota.grace_days", config.quota.grace_days.to_string()),
    ]);
    settings.extend([
        (
            "two_factor.key_file",
            format!(
                "{}{}",
                config.two_factor.key_file.display(),
                if config.two_factor.key_file.exists() {
                    ""
                } else {
                    " (missing)"
                }
            ),
        ),
        (
            "webdav.max_lock_timeout_secs",
            config.webdav.max_lock_timeout_secs.to_string(),
        ),
        ("logging.level", config.logging.level.as_str().to_owned()),
        ("logging.file", log_file),
        (
            "notify_push.enabled",
            config.notify_push.enabled.to_string(),
        ),
        ("admin.enabled", config.admin.enabled.to_string()),
        ("files_ui.enabled", config.files_ui.enabled.to_string()),
        ("admin.path", config.admin.path.clone()),
        ("relay.enabled", config.relay.enabled.to_string()),
    ]);
    if config.relay.enabled {
        settings.extend(relay_settings(&config.relay));
        settings.push((
            "connect.require_two_factor",
            config.connect.require_two_factor.to_string(),
        ));
    }
    match &config.licence {
        Some(licence) => settings.extend([
            (
                "licence.key_file",
                file_setting(Some(&licence.key_file), ""),
            ),
            ("licence.key_id", licence.key_id.clone()),
            ("licence.lifetime_days", licence.lifetime_days.to_string()),
            (
                "licence.renew_after_days",
                licence.renew_after_days.to_string(),
            ),
            ("licence.grace_days", licence.grace_days.to_string()),
        ]),
        None => settings.push(("licence", "(none: no licences issued)".to_owned())),
    }
    settings.push(("s3.enabled", config.s3.enabled.to_string()));
    if config.s3.enabled {
        settings.extend(s3_settings(&config.s3));
    }
    settings.push(("smtp.enabled", config.smtp.enabled.to_string()));
    if config.smtp.enabled {
        settings.extend(smtp_settings(&config.smtp));
    }
    settings.push(("wechat.enabled", config.wechat.enabled.to_string()));
    if config.wechat.enabled {
        settings.extend(wechat_settings(&config.wechat));
    }
    settings.extend(oauth_settings(&config));
    settings.push((
        "sign_in.terms_url",
        config
            .sign_in
            .terms_url
            .as_ref()
            .map_or_else(|| "(none)".to_owned(), ToString::to_string),
    ));
    settings.push((
        "pages.dir",
        config.pages.dir.as_ref().map_or_else(
            || "(none: no product pages)".to_owned(),
            |dir| dir.display().to_string(),
        ),
    ));
    settings.push(("sign_in.email_code", config.sign_in.email_code.to_string()));
    settings.push((
        "sign_in.email_signup",
        config.sign_in.email_signup.to_string(),
    ));
    settings.push((
        "billing.retention_years",
        config.billing.retention_years.to_string(),
    ));
    settings.push(("billing.due_days", config.billing.due_days.to_string()));
    for (key, value) in settings {
        println!("  {key:<31} {value}");
    }
    for product in config.products.iter() {
        println!(
            "  {:<31} {}",
            format!("products.{}", product.slug),
            product_summary(product)
        );
        if let Some(sale) = &product.sale {
            println!(
                "  {:<31} {}",
                format!("products.{}.sale", product.slug),
                sale_summary(sale)
            );
        }
        if !product.meters.is_empty() {
            println!(
                "  {:<31} {}",
                format!("products.{}.meters", product.slug),
                meters_summary(product)
            );
        }
    }

    let mut warnings = config.warnings();
    if crate::plugins::any(&config) {
        let set = crate::plugins::load(&super::plugin::bare_host()?, &config).await?;
        for (id, payment) in &config.payments {
            let Some(inspection) = set.inspections.get(&(World::Payment, id.clone())) else {
                continue;
            };
            println!(
                "  {:<31} {} (gono:commerce@{}, sha256 {}); {}; hosts: {}",
                format!("payments.{id}"),
                payment.plugin,
                inspection.version,
                inspection.sha256,
                payment.currencies.join(", "),
                if payment.http_hosts.is_empty() {
                    "(none)".to_owned()
                } else {
                    payment.http_hosts.join(", ")
                },
            );
            warnings.extend(
                payment
                    .keys
                    .values()
                    .filter_map(|path| crate::plugins::readable_by_others(path)),
            );
        }
        for product in config.products.iter() {
            let Some(inspection) = set.inspections.get(&(World::Product, product.slug.clone()))
            else {
                continue;
            };
            let hooks = set
                .products
                .get(&product.slug)
                .map(|plugin| plugin.hooks())
                .unwrap_or_default();
            println!(
                "  {:<31} gono:commerce@{}, sha256 {}; exports: {}; hosts: {}",
                format!("products.{}.plugin", product.slug),
                inspection.version,
                inspection.sha256,
                crate::plugins::exports(hooks),
                if product.http_hosts.is_empty() {
                    "(none)".to_owned()
                } else {
                    product.http_hosts.join(", ")
                },
            );
            warnings.extend(
                product
                    .keys
                    .values()
                    .filter_map(|path| crate::plugins::readable_by_others(path)),
            );
        }
    }
    if !warnings.is_empty() {
        println!();
        for warning in warnings {
            println!("warning: {warning}");
        }
    }
    if database {
        check_database(&config).await?;
    }
    Ok(())
}

/// What `serve` checks before it migrates the database ([`declared::check`]), without changing
/// the database: fails on what would stop the start, and prints warnings to stderr. The
/// installer runs it with a new release before it stops the old one.
async fn check_database(config: &Config) -> anyhow::Result<()> {
    refuse_root_on_foreign_install(config)?;
    let pool = db::connect(&config.db, OpenMode::MustExist)
        .await
        .context("open database")?;
    let checked = async {
        let findings = declared::check(&pool, &config.products).await?;
        let pending = db::has_pending_migrations(&pool).await?;
        Ok::<_, gono_server_core::Error>((findings, pending))
    }
    .await;
    pool.close().await;
    let (findings, pending) = checked.context("check the database against the configuration")?;
    for warning in findings.warnings() {
        eprintln!("warning: {warning}");
    }
    let refusals = findings.refusals();
    if !refusals.is_empty() {
        bail!(refusals.join("\n"));
    }
    println!();
    println!("Database OK: the configuration declares what it holds.");
    if findings.from_3x {
        println!("It is of a 3.x release: serve takes it to this release's schema.");
    } else if pending {
        println!("serve applies the migrations of this release to it.");
    }
    Ok(())
}

/// What a `[products.<slug>]` table declares: `licence-only; tiers default; plans month (1
/// month), year (12 months); plugin builtin:example`.
fn product_summary(product: &gono_server_core::products::Product) -> String {
    use gono_server_core::products::Length;
    let tiers: Vec<String> = product
        .tiers
        .iter()
        .map(|tier| {
            let mut text = tier.id.clone();
            if !tier.features.is_empty() {
                text.push_str(&format!(" [{}]", tier.features.join(", ")));
            }
            text
        })
        .collect();
    let plans: Vec<String> = product
        .plans
        .iter()
        .map(|plan| {
            let length = match plan.length() {
                Length::Months(1) => "1 month".to_owned(),
                Length::Months(months) => format!("{months} months"),
                Length::Days(1) => "1 day".to_owned(),
                Length::Days(days) => format!("{days} days"),
            };
            let length = match plan.is_perpetual() {
                true => format!("perpetual, {length} of updates"),
                false => length,
            };
            let tier = if product.tiers.len() > 1 {
                format!(", {}", plan.tier)
            } else {
                String::new()
            };
            let trial = if plan.trial { ", trial" } else { "" };
            if plan.credits {
                return format!("{} (credits)", plan.id);
            }
            format!("{} ({length}{tier}{trial})", plan.id)
        })
        .collect();
    let mut summary = format!(
        "{}; tiers {}; plans {}",
        product.class.as_str(),
        tiers.join(", "),
        if plans.is_empty() {
            "(none)".to_owned()
        } else {
            plans.join(", ")
        }
    );
    if let Some(plugin) = &product.plugin {
        summary.push_str(&format!("; plugin {plugin}"));
        if let Some(sha256) = &product.plugin_sha256 {
            summary.push_str(&format!(" (sha256 {sha256})"));
        }
    }
    summary
}

/// What the meters of a product charge: `relay_bytes CNY 0.80 per 1 GB, 10 GB a month
/// included; requests CNY 0.01 per 10000`.
fn meters_summary(product: &gono_server_core::products::Product) -> String {
    use gono_server_core::sales::decimal;
    product
        .meters
        .iter()
        .map(|meter| {
            let prices: Vec<String> = meter
                .prices
                .iter()
                .map(|(currency, price)| format!("{currency} {}", decimal(*price)))
                .collect();
            let mut text = format!("{} {} per {}", meter.id, prices.join(" / "), meter.unit);
            if let Some(included) = &meter.included {
                text.push_str(&format!(", {included} a month included"));
            }
            text
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// What a `[products.<slug>.sale]` table sells: `CNY: month 28.80, year 198.80; USD: year
/// 29.99; offer from … until … (CNY: year 98.80)`, times in UTC.
fn sale_summary(sale: &gono_server_core::sales::Sale) -> String {
    use gono_server_core::sales::{PriceList, decimal};
    let lists = |lists: &[PriceList]| {
        lists
            .iter()
            .map(|list| {
                let prices: Vec<String> = list
                    .prices
                    .iter()
                    .map(|(plan, amount)| format!("{plan} {}", decimal(*amount)))
                    .collect();
                format!("{}: {}", list.currency, prices.join(", "))
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let mut summary = lists(&sale.prices);
    if let Some(offer) = &sale.offer {
        let at = |secs| crate::files::view::when(crate::i18n::Lang::En, 0, secs).1;
        summary.push_str(&format!(
            "; offer from {} until {} ({})",
            at(offer.starts),
            at(offer.ends),
            lists(&offer.prices)
        ));
    }
    if !sale.channels.is_empty() {
        summary.push_str(&format!("; channels {}", sale.channels.join(", ")));
    }
    summary
}

/// The effective settings of the database. The MySQL URL carries no password (validation
/// refuses one), and the password file is named, never read here.
fn db_settings(db: &DbConfig) -> Vec<(&'static str, String)> {
    let mut settings = vec![("db.backend", db.backend.as_str().to_owned())];
    match db.backend {
        Backend::Sqlite => settings.push(("db.path", db.path.display().to_string())),
        Backend::MySql => {
            settings.push((
                "db.url",
                db.url
                    .as_ref()
                    .map_or_else(|| "(none)".to_owned(), ToString::to_string),
            ));
            settings.push((
                "db.password_file",
                db.password_file.as_ref().map_or_else(
                    || "(none: the account has no password)".to_owned(),
                    |file| {
                        format!(
                            "{}{}",
                            file.display(),
                            if file.exists() { "" } else { " (missing)" }
                        )
                    },
                ),
            ));
        }
    }
    settings.extend([
        ("db.max_connections", db.max_connections.to_string()),
        ("db.busy_timeout_secs", db.busy_timeout_secs.to_string()),
    ]);
    settings
}

/// The effective settings of enabled mail. The password file is named, never read here.
fn smtp_settings(smtp: &SmtpConfig) -> Vec<(&'static str, String)> {
    let none = || "(none)".to_owned();
    vec![
        ("smtp.host", smtp.host.clone().unwrap_or_else(none)),
        ("smtp.port", smtp.port.to_string()),
        ("smtp.security", smtp.security.as_str().to_owned()),
        (
            "smtp.username",
            smtp.username
                .clone()
                .unwrap_or_else(|| "(none: no authentication)".to_owned()),
        ),
        (
            "smtp.password_file",
            smtp.password_file.as_ref().map_or_else(none, |file| {
                format!(
                    "{}{}",
                    file.display(),
                    if file.exists() { "" } else { " (missing)" }
                )
            }),
        ),
        ("smtp.from", smtp.from.clone().unwrap_or_else(none)),
    ]
}

/// A file of the configuration, and whether it is missing.
fn file_setting(file: Option<&Path>, none: &str) -> String {
    file.map_or_else(
        || none.to_owned(),
        |file| {
            format!(
                "{}{}",
                file.display(),
                if file.exists() { "" } else { " (missing)" }
            )
        },
    )
}

/// The effective settings of the enabled mini program. The AppSecret's file is named, never
/// read here.
fn wechat_settings(wechat: &WeChatConfig) -> Vec<(&'static str, String)> {
    vec![
        (
            "wechat.app_id",
            wechat.app_id.clone().unwrap_or_else(|| "(none)".to_owned()),
        ),
        (
            "wechat.secret_file",
            file_setting(wechat.secret_file.as_deref(), "(none)"),
        ),
        (
            "wechat.qr_url_prefix",
            wechat
                .qr_url_prefix
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), ToString::to_string),
        ),
        (
            "wechat.verify_file",
            file_setting(wechat.verify_file.as_deref(), "(none)"),
        ),
        ("wechat.web_sign_in", wechat.web_sign_in.to_string()),
        ("wechat.allow_signup", wechat.allow_signup.to_string()),
        (
            "wechat.mobile_apps",
            if wechat.mobile_apps.is_empty() {
                "(none)".to_owned()
            } else {
                wechat
                    .mobile_apps
                    .iter()
                    .map(|app| {
                        format!(
                            "{} (secret {})",
                            app.app_id,
                            file_setting(Some(&app.secret_file), "(none)")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            },
        ),
    ]
}

/// The settings of `[oauth.google]` and `[oauth.github]`: each one's switch, and for an enabled
/// one its client ID, the secret's file (named, never read here), `allow_signup` and the
/// redirect URI to register in the provider's console.
fn oauth_settings(config: &Config) -> Vec<(&'static str, String)> {
    let mut settings = Vec::new();
    for (key, provider) in [
        ("google", &config.oauth.google),
        ("github", &config.oauth.github),
    ] {
        let [enabled, client_id, secret, signup, redirect] = if key == "google" {
            [
                "oauth.google.enabled",
                "oauth.google.client_id",
                "oauth.google.client_secret_file",
                "oauth.google.allow_signup",
                "oauth.google redirect URI",
            ]
        } else {
            [
                "oauth.github.enabled",
                "oauth.github.client_id",
                "oauth.github.client_secret_file",
                "oauth.github.allow_signup",
                "oauth.github redirect URI",
            ]
        };
        settings.push((enabled, provider.enabled.to_string()));
        if provider.enabled {
            settings.push((
                client_id,
                provider
                    .client_id
                    .clone()
                    .unwrap_or_else(|| "(none)".to_owned()),
            ));
            settings.push((
                secret,
                file_setting(provider.client_secret_file.as_deref(), "(none)"),
            ));
            settings.push((signup, provider.allow_signup.to_string()));
            settings.push((
                redirect,
                gono_server_core::config::oauth_redirect_uri(&config.server.base_url, key),
            ));
        }
    }
    settings
}

/// The effective settings of an enabled S3 API.
fn s3_settings(s3: &S3Config) -> Vec<(&'static str, String)> {
    vec![
        (
            "s3.public_url",
            s3.public_url
                .as_ref()
                .map_or_else(|| "(none)".to_owned(), ToString::to_string),
        ),
        ("s3.bind", s3.bind.to_string()),
        ("s3.region", s3.region.clone()),
        ("s3.bucket_folder", s3.bucket_folder.clone()),
        ("s3.allow_anonymous", s3.allow_anonymous.to_string()),
        ("s3.multipart_ttl_secs", s3.multipart_ttl_secs.to_string()),
        (
            "s3.virtual_host_domain",
            s3.virtual_host_domain
                .clone()
                .unwrap_or_else(|| "(none: path style only)".to_owned()),
        ),
    ]
}

/// The effective settings of an enabled relay.
fn relay_settings(relay: &RelayConfig) -> Vec<(&'static str, String)> {
    let optional = |value: Option<String>| value.unwrap_or_else(|| "(none)".to_owned());
    let path = |path: Option<&PathBuf>| optional(path.map(|path| path.display().to_string()));
    vec![
        (
            "relay.public_url",
            optional(relay.public_url.as_ref().map(ToString::to_string)),
        ),
        ("relay.bind", relay.bind.to_string()),
        (
            "relay.qad_bind",
            relay.qad_bind.map_or_else(
                || "(off: no QUIC address discovery)".to_owned(),
                |bind| bind.to_string(),
            ),
        ),
        ("relay.tls_cert", path(relay.tls_cert.as_ref())),
        ("relay.tls_key", path(relay.tls_key.as_ref())),
        (
            "relay.tls_reload_interval_secs",
            relay.tls_reload_interval_secs.to_string(),
        ),
        (
            "relay.allowed_endpoints",
            format!("{} device ids", relay.allowed_endpoints.len()),
        ),
        (
            "relay.max_client_bytes_per_sec",
            match (relay.max_client_bytes_per_sec, relay.max_client_burst_bytes) {
                (None, _) => "(unlimited)".to_owned(),
                (Some(rate), None) => rate.to_string(),
                (Some(rate), Some(burst)) => format!("{rate} (bursts of {burst} bytes)"),
            },
        ),
        (
            "relay.limited_bytes_per_sec",
            format!(
                "{} (bursts of {} bytes)",
                relay.limited_bytes_per_sec, relay.limited_burst_bytes
            ),
        ),
    ]
}
