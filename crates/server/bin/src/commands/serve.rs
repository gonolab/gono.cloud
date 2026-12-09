//! `gono-cloud serve`.

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::Context;
use dav_server::{DavHandler, DavMethodSet};
use gono_server_connect::{Connect, ConnectConfig};
use gono_server_core::{
    Config,
    db::{self, OpenMode},
    locks::LockStore,
    meta::MetaStore,
    quota::Quotas,
    settings,
    storage::DataLayout,
    two_factor, users,
};
use gono_server_dav::{DavService, ScopedFs, locks::SqliteLs};
use gono_server_nextcloud::{
    chunking::ChunkedUploads,
    notify_push::{self, Hub, PushSettings},
};
use gono_server_relay::{Admission, Relay};
use gono_server_s3::{S3Settings, S3State};
use tokio::{net::TcpListener, sync::Notify};

use super::{load_config, refuse_root_on_foreign_install};
use crate::{
    admin::{Admin, ServerInfo},
    app::{self, AppState},
    auth::Authenticator,
    files::Files,
    janitor::{DeletionNotices, EventDelivery, Janitor, QuotaReview, Reminders, ServiceGrants},
    logging::{self, Destination},
    mail::{Mailer, SmtpMailer},
    oauth::OAuth,
    ratelimit::RateLimiter,
    s3::S3Ui,
    shutdown,
    web::Web,
    wechat::WeChat,
};

/// How long the relay may take to stop once the HTTP server has.
const RELAY_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs the HTTP server until SIGTERM or Ctrl-C.
pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    let config = load_config(config_path)?;
    refuse_root_on_foreign_install(&config)?;
    let destination = config
        .logging
        .file
        .clone()
        .map_or(Destination::Stdout, Destination::File);
    let _log_guard = logging::init(config.logging.level, destination)?;

    let config_path = std::path::absolute(config_path).unwrap_or_else(|_| config_path.into());
    let result = serve(config, config_path).await;
    if let Err(err) = &result {
        // Also record fatal errors in the log, which may be a file.
        tracing::error!("{err:#}");
    }
    result
}

/// Why `serve` does not start when the database holds records of products the configuration
/// does not declare.
fn undeclared_products(undeclared: &[gono_server_core::entitlements::Undeclared]) -> String {
    let products: Vec<String> = undeclared
        .iter()
        .map(|product| {
            let counts: Vec<String> = [
                (product.licences, "devices with a licence"),
                (product.entitlements, "entitlements"),
                (product.code_batches, "batches of codes"),
                (product.orders, "orders"),
            ]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, what)| format!("{count} {what}"))
            .collect();
            format!("{} ({})", product.product, counts.join(", "))
        })
        .collect();
    format!(
        "the database holds records of products that the configuration does not declare: {}. \
         Without [products.<slug>] a product is a remote one, and the devices of a licence-only \
         product would lose their licences. Declare each again (a product need not be on \
         sale), then start the server again.",
        products.join("; ")
    )
}

async fn serve(config: Config, config_path: std::path::PathBuf) -> anyhow::Result<()> {
    let started_at = db::unix_now();
    for warning in config.warnings() {
        tracing::warn!("{warning}");
    }

    let pool = db::connect(&config.db, OpenMode::MustExist)
        .await
        .context("open database")?;
    db::migrate(&pool)
        .await
        .context("apply database migrations")?;
    if users::count(&pool).await? == 0 {
        tracing::warn!("no user accounts exist; run `gono-cloud init`");
    }
    // A product left out of the configuration would be a remote one, and its devices would
    // lose their licences without a word (design 3): its records stop the start.
    let undeclared = gono_server_core::entitlements::undeclared(&pool, &config.products).await?;
    if !undeclared.is_empty() {
        anyhow::bail!(undeclared_products(&undeclared));
    }
    let layout = DataLayout::new(&config.storage.data_dir);
    layout.open().context("open data directory")?;
    let case_insensitive = match layout.is_case_insensitive() {
        Ok(true) => {
            tracing::warn!(
                data_dir = %layout.root().display(),
                "the data directory is on a case-insensitive file system: names that differ \
                 only in case (Report.pdf, report.pdf) cannot coexist, although clients on \
                 other systems may create them; a case-sensitive file system is recommended"
            );
            Some(true)
        }
        Ok(false) => Some(false),
        Err(err) => {
            tracing::warn!(error = %err, "cannot tell whether the data directory ignores case");
            None
        }
    };
    // The plugins of [payments.*] and [products.*], before anything listens: one that does not
    // load stops the start. `plugin reload` and SIGHUP load them again. The engine calls the
    // product plugins through hooks in the products' registry, which read the same plugins.
    let plugins = Arc::new(gono_server_plugins::Plugins::default());
    let products = {
        let mut products = config.products.clone();
        products.set_hooks(Arc::new(gono_server_plugins::engine::PluginHooks(
            Arc::clone(&plugins),
        )));
        Arc::new(products)
    };
    // The `wechat` import of payment plugins, served once the mini program is set up, and
    // whom the refunds of a product plugin's `revoke` are told, once the state is built.
    let plugin_wechat = Arc::new(crate::wechat::pay::PluginWeChat::default());
    let plugin_refunds = Arc::new(gono_server_plugins::engine::Refunds::default());
    let plugins_task = crate::plugins::start(
        &config,
        config_path.clone(),
        &pool,
        &plugins,
        &products,
        crate::plugins::Served {
            wechat: Arc::clone(&plugin_wechat),
            refunds: Arc::clone(&plugin_refunds),
        },
    )
    .await?;
    // The services that entitlements grant, as the products grant them now: a tier that gained
    // or lost a service in the configuration counts from this start on.
    let refreshed =
        gono_server_core::service_grants::refresh_all(&pool, &products, db::unix_now()).await?;
    if refreshed > 0 {
        tracing::debug!(refreshed, "refreshed the services that entitlements grant");
    }
    // The services metered usage grants, as the metered product names them now: a change of
    // the configuration counts from this start on.
    gono_server_core::metering::keep_services(&pool, &products).await?;
    let purged = LockStore::new(pool.clone())
        .purge_expired(db::unix_now())
        .await?;
    if purged > 0 {
        tracing::debug!(purged, "removed expired WebDAV locks");
    }

    // Mail: the password file is read now, before anything listens, so that a missing one
    // stops the start.
    let mailer = if config.smtp.enabled {
        let mailer = SmtpMailer::new(&config.smtp, &config.server.base_url)
            .context("set up the mail server of [smtp]")?;
        if let Some(file) = &config.smtp.password_file {
            warn_if_readable_by_others(file, "smtp.password_file");
        }
        // Whether the email features exist is logged once the key file is known (below).
        Some((
            mailer.server().to_owned(),
            Arc::new(mailer) as Arc<dyn Mailer>,
        ))
    } else {
        None
    };
    // The WeChat mini program: the AppSecret and the verification file are read now as well.
    let wechat = if config.wechat.enabled {
        let wechat = WeChat::from_config(&config.wechat)
            .context("set up the WeChat mini program of [wechat]")?;
        if let Some(file) = &config.wechat.secret_file {
            warn_if_readable_by_others(file, "wechat.secret_file");
        }
        for app in &config.wechat.mobile_apps {
            warn_if_readable_by_others(&app.secret_file, "wechat.mobile_apps secret_file");
        }
        let messages: Vec<&str> = wechat
            .message_templates()
            .into_iter()
            .map(|(message, _)| message.as_str())
            .collect();
        tracing::info!(
            app_id = wechat.app_id(),
            qr_url_prefix = %wechat.qr_url_prefix(),
            verify_file = wechat.verify_file_name(),
            mobile_apps = ?wechat.mobile_app_ids(),
            ?messages,
            "WeChat mini program enabled"
        );
        Some(Arc::new(wechat))
    } else {
        None
    };
    // Google and GitHub sign-in: the client secrets are read now as well.
    let oauth = OAuth::from_config(&config).context("set up the sign-in of [oauth]")?;
    for (key, provider) in config.oauth_providers() {
        if let Some(file) = &provider.client_secret_file {
            let secret_key = if key == "google" {
                "oauth.google.client_secret_file"
            } else {
                "oauth.github.client_secret_file"
            };
            warn_if_readable_by_others(file, secret_key);
        }
        tracing::info!(
            provider = key,
            allow_signup = provider.allow_signup,
            "third-party sign-in enabled"
        );
    }
    let oauth = oauth.map(Arc::new);
    let bind = config.server.bind;
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("listen on {bind}"))?;
    let local_addr = listener.local_addr().context("read listener address")?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        address = %local_addr,
        base_url = %config.server.base_url,
        "listening"
    );

    // The account service (device registration and signing out) needs an HTTPS origin, since
    // devices send their credentials to it. With the relay it also serves remote connectivity:
    // the device directory admits devices to the relay, and the control channel.
    let base_url = &config.server.base_url;
    let connect = if ConnectConfig::allowed_origin(base_url) {
        let relay_url = if config.relay.enabled {
            Some(
                config
                    .relay
                    .public_url
                    .clone()
                    .context("relay.public_url is not set")?,
            )
        } else {
            None
        };
        let remote = relay_url.is_some();
        let connect = Connect::new(
            pool.clone(),
            ConnectConfig {
                base_url: base_url.clone(),
                relay_url,
                require_two_factor: config.connect.require_two_factor,
                products: Arc::clone(&products),
            },
        )
        .await
        .context("read the device directory")?;
        if remote {
            tracing::info!("device registration and remote connectivity enabled at /gono/v1/");
        } else {
            tracing::info!(
                "device registration enabled at /gono/v1/ for licence-only products; remote \
                 access is off"
            );
        }
        Some(connect)
    } else {
        if config.relay.enabled {
            tracing::warn!(
                "remote connectivity is off: it needs an https server.base_url; the relay admits \
                 only relay.allowed_endpoints"
            );
        }
        None
    };

    // Licences are issued by the account service, with the key of `[licence]`. A configured key
    // that cannot be read stops the start.
    let licences = match &connect {
        Some(_) => crate::account_api::Licences::from_config(
            &config,
            &gono_server_connect::origin(base_url),
        )?
        .map(Arc::new),
        None => None,
    };
    if let (Some(licences), Some(licence)) = (&licences, &config.licence) {
        warn_if_readable_by_others(&licence.key_file, "licence.key_file");
        tracing::info!(
            key_id = licences.key.kid(),
            public_key = %licences.key.public_key_hex(),
            "licences issued at /gono/v1/licence"
        );
    } else if config.licence.is_some() {
        tracing::warn!(
            "[licence] is set, but the account service is off: it needs an https server.base_url"
        );
    }

    // The relay serves devices beside the HTTP server. A relay that cannot start stops the
    // start, like any other configuration error; one that fails later is logged and leaves the
    // file server running.
    let relay_stop = Arc::new(Notify::new());
    let (relay_status, relay_task) = if config.relay.enabled {
        let admission = connect
            .as_ref()
            .filter(|connect| connect.offers_remote_access())
            .map(|connect| connect.directory() as Arc<dyn Admission>);
        let relay = Relay::spawn(&config.relay, admission)
            .await
            .context("start the relay")?;
        let status = relay.status();
        if let Some(connect) = &connect {
            connect.set_relay(status.clone());
        }
        let stop = Arc::clone(&relay_stop);
        let task = tokio::spawn(async move {
            if let Err(err) = relay.run_until(stop.notified()).await {
                tracing::error!("{err:#}");
            }
        });
        (Some(status), Some(task))
    } else {
        (None, None)
    };

    // notify_push announces changes committed from now on; older ones are history.
    let push = if config.notify_push.enabled {
        let watermark = MetaStore::new(pool.clone())
            .latest_change_id()
            .await
            .context("read the change log")?;
        Some(Hub::new(
            PushSettings::from_config(&config.notify_push),
            watermark,
        ))
    } else {
        None
    };
    let mut meta = MetaStore::new(pool.clone());
    if let Some(hub) = &push {
        meta = meta.with_sink(hub.clone());
    }
    let feed = push
        .clone()
        .map(|hub| tokio::spawn(notify_push::run_feed(hub, meta.clone())));

    // One quota per account, for every way of storing files (`[quota]`, the tiers' quotas).
    let quotas = Quotas::new(pool.clone(), Arc::clone(&products), config.quota.clone());
    let dav = dav_service(
        Duration::from_secs(config.webdav.max_lock_timeout_secs),
        layout,
        meta,
        Some(quotas.clone()),
    )
    .await?;
    let uploads = ChunkedUploads::new(dav.fs().clone(), LockStore::new(pool.clone()));
    let sealing_key = two_factor_key(&config, &pool).await?;
    // Payment plugins with `wechat = true` sign with the mini program's session keys.
    if let Some(wechat) = &wechat
        && config.payments.values().any(|payment| payment.wechat)
    {
        plugin_wechat.serve(pool.clone(), Arc::clone(wechat), sealing_key.clone());
    }

    // The S3 API on a listener of its own: a host name of its own, behind the reverse proxy.
    let s3 = if config.s3.enabled {
        let key = sealing_key.clone().context(
            "the S3 API needs two_factor.key_file: the secrets of S3 access keys are encrypted \
             with it",
        )?;
        let state = S3State::new(
            pool.clone(),
            dav.fs().clone(),
            LockStore::new(pool.clone()),
            key,
            S3Settings {
                region: config.s3.region.clone(),
                bucket_folder: config.s3.bucket_folder.clone(),
                allow_anonymous: config.s3.allow_anonymous,
                multipart_ttl_secs: config.s3.multipart_ttl_secs,
                virtual_host_domain: config.s3.virtual_host_domain.clone(),
                website_domain: config.s3.website_domain.clone(),
            },
        );
        let bind = config.s3.bind;
        let listener = TcpListener::bind(bind)
            .await
            .with_context(|| format!("listen on s3.bind {bind}"))?;
        tracing::info!(
            address = %listener.local_addr().context("read the S3 listener address")?,
            public_url = config.s3.public_url.as_ref().map(ToString::to_string),
            anonymous = config.s3.allow_anonymous,
            virtual_host_domain = config.s3.virtual_host_domain.as_deref(),
            website_domain = config.s3.website_domain.as_deref(),
            "S3 API listening"
        );
        let router = crate::s3::router(
            state.clone(),
            Arc::new(config.server.trusted_proxies.clone()),
        );
        let task = tokio::spawn(shutdown::serve(listener, router, || {}));
        Some((state, task))
    } else {
        None
    };
    let janitor = Janitor {
        db: pool.clone(),
        uploads: uploads.clone(),
        s3: s3.as_ref().map(|(state, _)| state.clone()),
        layout: dav.fs().layout().clone(),
        deleted_retention_secs: config.storage.deleted_retention_secs(),
        billing_retention_years: config.billing.retention_years,
        // The reminders link to the purchase page, which needs licences; they carry no code,
        // so they do not wait for two_factor.key_file like the other mail. The mini program's
        // reminders of auto-renewal need no mail.
        reminders: (licences.is_some()
            && products.iter().any(|product| product.sale.is_some())
            && (mailer.is_some() || reminds_mini_program(&config)))
        .then(|| Reminders {
            mailer: mailer.as_ref().map(|(_, mailer)| mailer.clone()),
            base_url: config.server.base_url.clone(),
            products: Arc::clone(&products),
            plugins: Arc::clone(&plugins),
        }),
        quota: Some(QuotaReview {
            quotas,
            mailer: mailer.as_ref().map(|(_, mailer)| mailer.clone()),
            base_url: config.server.base_url.clone(),
            utc_offset: crate::janitor::notice_offset(&products),
        }),
        deletions: mailer.as_ref().map(|(_, mailer)| DeletionNotices {
            mailer: mailer.clone(),
            base_url: config.server.base_url.clone(),
            utc_offset: crate::janitor::notice_offset(&products),
        }),
    }
    .spawn();
    let delivery = EventDelivery {
        db: pool.clone(),
        plugins: Arc::clone(&plugins),
    }
    .spawn();
    let service_grants = ServiceGrants {
        db: pool.clone(),
        products: Arc::clone(&products),
        mailer: mailer.as_ref().map(|(_, mailer)| mailer.clone()),
        base_url: config.server.base_url.clone(),
        utc_offset: crate::janitor::notice_offset(&products),
    }
    .spawn();
    // Metered usage, when a product prices it (`crate::metered`): the relay, S3 and the HTTP
    // server count; the task writes the counts and charges them.
    // Each product with meters meters the services it grants (D45).
    for product in products.metered() {
        tracing::info!(product = %product.slug, "metered usage priced");
    }
    let metering = products
        .metered()
        .next()
        .is_some()
        .then(|| crate::metered::Metering {
            db: pool.clone(),
            products: Arc::clone(&products),
            counters: gono_server_core::metering::Counters::new(&products),
            due_days: config.billing.due_days,
            mailer: mailer.as_ref().map(|(_, mailer)| mailer.clone()),
            base_url: config.server.base_url.clone(),
        });
    if let Some(metering) = &metering {
        if let Some(connect) = &connect {
            connect.directory().meter_with(metering.counters.clone());
        }
        if let Some((state, _)) = &s3 {
            state.meter_with(metering.counters.clone());
        }
    }
    let metering_task = metering.clone().map(crate::metered::Metering::spawn);
    let auth = Arc::new(Authenticator::new(
        pool.clone(),
        Arc::new(RateLimiter::new()),
    ));
    // The HTML sign-in has a limiter of its own: failing devices must not block it, and its
    // policy differs (see `crate::ratelimit`).
    let mut web = Web::new(
        pool.clone(),
        Arc::new(RateLimiter::new()),
        &config.server.base_url,
    );
    // The codes of the email features are keyed with two_factor.key_file: without it, mail is
    // as good as off (`AppState::email`).
    let mailer = match (mailer, &sealing_key) {
        (Some((server, mailer)), Some(_)) => {
            tracing::info!(%server, "mail enabled: email addresses and password resets");
            Some(mailer)
        }
        (Some((server, _)), None) => {
            tracing::warn!(
                %server,
                "email addresses and password resets are unavailable although [smtp] is \
                 enabled: their codes are keyed with two_factor.key_file, which is missing \
                 (see the warning above)"
            );
            None
        }
        (None, _) => None,
    };
    if let Some(key) = sealing_key {
        web = web.with_two_factor_key(key);
    }
    let web = Arc::new(web);
    let admin = if config.admin.enabled {
        let info = ServerInfo {
            started_at,
            instance_id: dav.fs().instance_id().to_owned(),
            bind: local_addr,
            trusted_proxies: config.server.trusted_proxies.clone(),
            config_path,
            log: format!(
                "{} → {}",
                config.logging.level.as_str(),
                config
                    .logging
                    .file
                    .as_ref()
                    .map_or_else(|| "stdout".to_owned(), |file| file.display().to_string())
            ),
            data_dir: config.storage.data_dir.clone(),
            db_path: (config.db.backend == db::Backend::Sqlite).then(|| config.db.path.clone()),
            database: config.db.describe(),
            case_insensitive,
            lock_timeout_secs: config.webdav.max_lock_timeout_secs,
            push: push.as_ref().map(|hub| *hub.settings()),
            relay: relay_status,
            warnings: config.warnings(),
        };
        tracing::info!(path = %config.admin.path, "web admin UI enabled");
        Some(Arc::new(Admin::new(&config.admin.path, info)))
    } else {
        None
    };
    let files = if config.files_ui.enabled {
        tracing::info!("web file UI enabled at /apps/files/");
        Some(Arc::new(Files::new()))
    } else {
        None
    };
    let state = AppState {
        db: pool.clone(),
        plugins,
        auth,
        dav,
        uploads,
        web,
        base_url: Arc::new(config.server.base_url.clone()),
        flow_starts: Arc::new(RateLimiter::new()),
        trusted_proxies: Arc::new(config.server.trusted_proxies.clone()),
        push: push.clone(),
        admin,
        files,
        connect: connect.clone(),
        s3: S3Ui::from_config(&config.s3).map(Arc::new),
        mailer,
        wechat,
        oauth,
        code_sign_in: config.sign_in.email_code.then(|| {
            Arc::new(crate::code_sign_in::CodeSignIn::new(
                config.sign_in.email_signup,
            ))
        }),
        terms_url: config.sign_in.terms_url.clone().map(Arc::new),
        restores: Default::default(),
        code_attempts: Default::default(),
        products,
        pages: config.pages.dir.clone().map(Arc::new),
        billing_retention_years: config.billing.retention_years,
        metering: metering.as_ref().map(|metering| metering.counters.clone()),
        licences,
    };
    let connect_task = connect.clone().map(|connect| tokio::spawn(connect.run()));
    // A refund that a product plugin's `revoke` records tells the account what it moved back,
    // as an admin's refund does.
    plugin_refunds.install(Arc::new(crate::payments::Engine::of(&state)));
    // Pending orders and refunds at the payment channels (`crate::payments`).
    let payments_task = crate::payments::Watcher {
        engine: crate::payments::Engine::of(&state),
    }
    .spawn();
    // Auto-renewal: mandates to charge, sign and cancel at the channels (`crate::renewals`).
    let renewals_task = crate::renewals::Renewer {
        engine: crate::payments::Engine::of(&state),
    }
    .spawn();
    // The mini program's subscription messages, while a template is configured.
    let messages_task = state.wechat.as_ref().and_then(|wechat| {
        let api = wechat.message_api()?;
        Some(tokio::spawn(crate::wechat::messages::run(
            pool.clone(),
            Arc::clone(wechat),
            api,
        )))
    });
    let on_signal = {
        let push = push.clone();
        let connect = connect.clone();
        let relay_stop = Arc::clone(&relay_stop);
        move || {
            if let Some(hub) = push {
                hub.shut_down();
            }
            if let Some(connect) = connect {
                connect.shut_down();
            }
            // Relay connections are not HTTP requests of this server: end them at once.
            relay_stop.notify_one();
        }
    };
    let result = shutdown::serve(listener, app::router(state), on_signal).await;
    // The S3 listener got the same signal and has the same grace period.
    if let Some((_, task)) = s3 {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!(error = %err, "the S3 listener failed"),
            Err(err) => tracing::warn!(error = %err, "the S3 listener stopped abnormally"),
        }
    }
    if let Some(hub) = &push {
        hub.shut_down();
    }
    if let Some(task) = relay_task {
        relay_stop.notify_one();
        if tokio::time::timeout(RELAY_STOP_TIMEOUT, task)
            .await
            .is_err()
        {
            tracing::warn!("the relay did not stop in time");
        }
    }
    if let Some(feed) = feed {
        feed.abort();
    }
    if let Some(connect) = &connect {
        connect.shut_down();
    }
    if let Some(task) = connect_task {
        task.abort();
    }
    if let Some(task) = messages_task {
        task.abort();
    }
    janitor.abort();
    payments_task.abort();
    renewals_task.abort();
    delivery.abort();
    service_grants.abort();
    // What was counted since the last minute is written before the server stops.
    if let Some(task) = metering_task {
        task.abort();
    }
    if let Some(metering) = &metering {
        metering.flush(db::unix_now()).await;
    }
    plugins_task.abort();
    pool.close().await;
    tracing::info!("stopped");
    result
}

/// The key of two-step verification (`two_factor.key_file`). A missing file is created when
/// no account has two-step verification yet; without it, enrolled accounts could not sign in,
/// so its absence stops the start then. When it cannot be created, two-step verification is
/// unavailable and the start goes on.
/// Whether the mini program sends reminders of auto-renewal: it is on, with a template of the
/// reminder or of the price to accept.
fn reminds_mini_program(config: &Config) -> bool {
    let templates = &config.wechat.templates;
    config.wechat.enabled
        && (templates.renewal_reminder.is_some() || templates.renewal_price.is_some())
}

async fn two_factor_key(
    config: &Config,
    pool: &db::Pool,
) -> anyhow::Result<Option<two_factor::Key>> {
    let path = &config.two_factor.key_file;
    let read = |path: &Path| {
        two_factor::Key::load(path)
            .with_context(|| format!("read two_factor.key_file {}", path.display()))
    };
    if let Some(key) = read(path)? {
        warn_if_readable_by_others(path, "two_factor.key_file");
        return Ok(Some(key));
    }
    if two_factor::any_enrolled(pool).await? {
        anyhow::bail!(
            "two_factor.key_file {} is missing, but accounts have two-step verification on: \
             restore the file from a backup, or reset their two-step verification with \
             `gono-cloud user reset-two-factor`",
            path.display()
        );
    }
    match two_factor::Key::create(path) {
        Ok(created) => {
            if created {
                tracing::info!(path = %path.display(), "created the two-step verification key");
            }
            // Another process may have created it meanwhile: then its key is the one to use.
            let key = read(path)?;
            if key.is_none() {
                tracing::warn!(
                    path = %path.display(),
                    "two-step verification is unavailable: two_factor.key_file is a symbolic \
                     link to a missing file; restore its target or remove the link"
                );
            }
            Ok(key)
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "two-step verification is unavailable: two_factor.key_file does not exist and \
                 cannot be created; create it with 32 random bytes, readable by the service \
                 (docs/deployment.md)"
            );
            Ok(None)
        }
    }
}

/// Warns when the secret file of configuration key `key` is readable by everyone.
fn warn_if_readable_by_others(path: &Path, key: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.permissions().mode() & 0o004 != 0
        {
            tracing::warn!(
                path = %path.display(),
                "{key} is readable by every user of this host; make it 0640"
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (path, key);
}

/// Builds the one `DavHandler` of the process and the service around it. Every metadata
/// change goes through `meta`, which publishes it to its sink. Writes must fit `quotas`, when
/// given.
pub(crate) async fn dav_service(
    max_lock_timeout: Duration,
    layout: DataLayout,
    meta: MetaStore,
    quotas: Option<Quotas>,
) -> anyhow::Result<DavService> {
    let pool = meta.pool().clone();
    let instance_id = settings::instance_id(&pool)
        .await
        .context("read the instance id")?;
    let mut fs = ScopedFs::new(layout, meta, instance_id);
    if let Some(quotas) = quotas {
        fs = fs.with_quotas(quotas);
    }
    let locks = SqliteLs::new(LockStore::new(pool), max_lock_timeout);
    // REPORT (filter-files) is served outside dav-server; CalDAV and CardDAV are not offered.
    let mut methods = DavMethodSet::all();
    for method in [
        dav_server::DavMethod::Report,
        dav_server::DavMethod::MkCalendar,
        dav_server::DavMethod::MkAddressbook,
    ] {
        methods.remove(method);
    }
    let handler = DavHandler::builder()
        .filesystem(Box::new(fs.clone()))
        .locksystem(locks)
        .methods(methods)
        .build_handler();
    Ok(DavService::new(handler, fs))
}

#[cfg(test)]
mod tests {
    use gono_server_core::entitlements::Undeclared;

    use super::*;

    #[test]
    fn undeclared_products_are_named_with_their_records() {
        let message = undeclared_products(&[Undeclared {
            product: "old-app".to_owned(),
            licences: 2,
            entitlements: 3,
            code_batches: 0,
            orders: 1,
        }]);
        assert!(
            message.contains("old-app (2 devices with a licence, 3 entitlements, 1 orders)"),
            "{message}"
        );
        assert!(message.contains("Declare each again"), "{message}");
    }
}
