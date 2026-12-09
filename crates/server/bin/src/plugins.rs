//! The server's plugins (`[payments.*]` and the `plugin` of `[products.*]`): loaded before the
//! server listens, and loaded again when `gono-cloud plugin reload` asks (it counts up a
//! setting that this module polls) or on SIGHUP. A reload re-reads the configuration file's
//! plugins (the products' catalogue stays as the server started with it) and replaces every
//! plugin at once, or none: when one of them does not load, the old ones stay.
//!
//! The payment engine (`crate::payments`) calls the payment plugins through `AppState::plugins`.
//! The engine calls the product plugins through the hooks installed in the products' registry
//! ([`gono_server_plugins::engine::PluginHooks`]), which read the same [`Plugins`]; each load
//! also writes which products take events (`events::set_listeners`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use gono_server_core::{
    Config,
    config::QuotaConfig,
    db::{self, Pool},
    events, plugin_store,
    products::Products,
    quota::Quotas,
};
use gono_server_plugins::{
    Host, Plugins, Set,
    engine::{EngineAccounts, EngineCommerce, PluginHooks, Refunds},
    services::Services,
};

/// How often `serve` looks whether `plugin reload` asked for a reload.
const POLL: Duration = Duration::from_secs(5);

/// The plugin host of the server: the store in the database, HTTPS to the internet, and the
/// engine's `accounts` (with the quotas of `quota`) and `commerce` over `products`. Outside
/// `serve` (the commands): a refund that a product plugin's `revoke` records moves a mandate
/// back without telling the account, and the log says so.
pub(crate) fn host(
    pool: &Pool,
    products: &Arc<Products>,
    quota: &QuotaConfig,
) -> anyhow::Result<Host> {
    host_with(pool, products, quota, None)
}

/// What `serve` hands its plugin host beyond the engine: the mini program's `wechat` import
/// ([`crate::wechat::pay`]), and whom to tell of the refunds of a product plugin's `revoke`
/// (the payment engine, installed once the server's state is built).
#[derive(Clone)]
pub(crate) struct Served {
    pub wechat: Arc<crate::wechat::pay::PluginWeChat>,
    pub refunds: Arc<Refunds>,
}

/// [`host`] with what `serve` hands it: payment plugins with `wechat = true` get the mini
/// program's `wechat` import, and the refunds of `revoke` are told.
fn host_with(
    pool: &Pool,
    products: &Arc<Products>,
    quota: &QuotaConfig,
    served: Option<&Served>,
) -> anyhow::Result<Host> {
    let internet = gono_server_plugins::internet().map_err(anyhow::Error::msg)?;
    let server = Services::server(pool.clone(), internet);
    Ok(Host::new(Services {
        accounts: Arc::new(EngineAccounts {
            pool: pool.clone(),
            quotas: Quotas::new(pool.clone(), Arc::clone(products), quota.clone()),
        }),
        commerce: Arc::new(EngineCommerce {
            pool: pool.clone(),
            products: Arc::clone(products),
            refunds: served.map_or_else(Arc::default, |served| Arc::clone(&served.refunds)),
        }),
        wechat: match served {
            Some(served) => served.wechat.clone(),
            None => server.wechat.clone(),
        },
        ..server
    })?)
}

/// Whether `config` names any plugin.
pub(crate) fn any(config: &Config) -> bool {
    !config.payments.is_empty() || config.products.iter().any(|p| p.plugin.is_some())
}

/// Loads every plugin of `config`, payments and products, or fails naming each one that did
/// not load.
pub(crate) async fn load(host: &Host, config: &Config) -> anyhow::Result<Set> {
    let keys = config
        .payments
        .values()
        .flat_map(|payment| payment.keys.values())
        .chain(
            config
                .products
                .iter()
                .flat_map(|product| product.keys.values()),
        );
    for path in keys {
        warn_if_readable_by_others(path);
    }
    let base_url = config.server.base_url.as_str().trim_end_matches('/');
    let mut list: Vec<String> = Vec::new();
    let mut set = match gono_server_plugins::load_payments(host, &config.payments, base_url).await {
        Ok(set) => set,
        Err(errors) => {
            list.extend(
                errors
                    .iter()
                    .map(|(id, error)| format!("[payments.{id}]: {error}")),
            );
            Set::default()
        }
    };
    if let Err(errors) =
        gono_server_plugins::load_products(host, &config.products, base_url, &mut set).await
    {
        list.extend(
            errors
                .iter()
                .map(|(slug, error)| format!("[products.{slug}]: {error}")),
        );
    }
    if !list.is_empty() {
        bail!("plugins did not load:\n  {}", list.join("\n  "))
    }
    Ok(set)
}

/// The products of `config` with the hooks of their plugins, for a command that changes
/// entitlements outside the server: the product plugins load as the server's do.
pub(crate) async fn products_with_hooks(
    config: &Config,
    pool: &Pool,
) -> anyhow::Result<Arc<Products>> {
    let plugins = Arc::new(Plugins::default());
    let mut products = config.products.clone();
    products.set_hooks(Arc::new(PluginHooks(Arc::clone(&plugins))));
    let products = Arc::new(products);
    if products.iter().any(|product| product.plugin.is_some()) {
        let host = host(pool, &products, &config.quota)?;
        let base_url = config.server.base_url.as_str().trim_end_matches('/');
        let mut set = Set::default();
        if let Err(errors) =
            gono_server_plugins::load_products(&host, &products, base_url, &mut set).await
        {
            let list: Vec<String> = errors
                .iter()
                .map(|(slug, error)| format!("[products.{slug}]: {error}"))
                .collect();
            bail!("plugins did not load:\n  {}", list.join("\n  "))
        }
        plugins.replace(set);
    }
    Ok(products)
}

/// Writes which products' plugins take events, so that changes queue events for those only.
async fn listen(pool: &Pool, set: &Set) -> anyhow::Result<()> {
    let listeners: Vec<String> = set
        .products
        .iter()
        .filter(|(_, plugin)| plugin.hooks().on_event)
        .map(|(slug, _)| slug.clone())
        .collect();
    events::set_listeners(pool, &listeners, db::unix_now()).await?;
    Ok(())
}

fn describe(set: &Set) {
    for ((world, id), inspection) in &set.inspections {
        tracing::info!(
            world = %world,
            id,
            sha256 = %inspection.sha256,
            version = %inspection.version,
            "plugin loaded"
        );
    }
}

/// Loads the plugins of `config` into `plugins` and keeps them current. Fails when one does
/// not load: a server must not run without a payment channel or a product plugin its
/// configuration names.
pub(crate) async fn start(
    config: &Config,
    config_path: PathBuf,
    pool: &Pool,
    plugins: &Arc<Plugins>,
    products: &Arc<Products>,
    served: Served,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let host = if any(config) {
        let host = host_with(pool, products, &config.quota, Some(&served))?;
        let set = load(&host, config).await?;
        describe(&set);
        listen(pool, &set).await?;
        plugins.replace(set);
        Some(host)
    } else {
        listen(pool, &Set::default()).await?;
        None
    };
    Ok(tokio::spawn(keep_current(
        host,
        Arc::clone(plugins),
        Arc::clone(products),
        config_path,
        pool.clone(),
        served,
    )))
}

/// Reloads the plugins whenever a reload is asked for.
async fn keep_current(
    mut host: Option<Host>,
    plugins: Arc<Plugins>,
    products: Arc<Products>,
    config_path: PathBuf,
    pool: Pool,
    served: Served,
) {
    let mut seen = plugin_store::reload_requests(&pool).await.unwrap_or(0);
    #[cfg(unix)]
    let mut hangup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(stream) => Some(stream),
        Err(err) => {
            tracing::warn!(error = %err, "cannot listen for SIGHUP; plugin reload still works");
            None
        }
    };
    loop {
        #[cfg(unix)]
        let signalled = async {
            match &mut hangup {
                Some(stream) => {
                    stream.recv().await;
                }
                None => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let signalled = std::future::pending::<()>();
        let why = tokio::select! {
            () = tokio::time::sleep(POLL) => {
                match plugin_store::reload_requests(&pool).await {
                    Ok(count) if count != seen => {
                        seen = count;
                        "gono-cloud plugin reload"
                    }
                    Ok(_) => continue,
                    Err(err) => {
                        tracing::debug!(error = %err, "cannot read whether plugins should reload");
                        continue;
                    }
                }
            }
            () = signalled => "SIGHUP",
        };
        tracing::info!("reloading plugins ({why})");
        match reload(&mut host, &config_path, &pool, &products, &served).await {
            Ok(set) => {
                describe(&set);
                if let Err(err) = listen(&pool, &set).await {
                    tracing::error!("{err:#}; the plugins stay as they were");
                    continue;
                }
                plugins.replace(set);
                tracing::info!("plugins reloaded");
            }
            Err(err) => tracing::error!("{err:#}; the plugins stay as they were"),
        }
    }
}

async fn reload(
    host: &mut Option<Host>,
    config_path: &Path,
    pool: &Pool,
    products: &Arc<Products>,
    served: &Served,
) -> anyhow::Result<Set> {
    let config = Config::load(config_path)?;
    if !any(&config) {
        return Ok(Set::default());
    }
    // A server started without plugins gets its host now, served as at the start.
    if host.is_none() {
        *host = Some(host_with(pool, products, &config.quota, Some(served))?);
    }
    let host = host.as_ref().expect("the host was just set");
    load(host, &config).await
}

/// The hooks a product plugin exports, for people: `may-buy, handle`, or `(none)`.
pub(crate) fn exports(hooks: gono_server_plugins::Hooks) -> String {
    let names: Vec<&str> = [
        (hooks.may_buy, "may-buy"),
        (hooks.adjust_grant, "adjust-grant"),
        (hooks.licence_claims, "licence-claims"),
        (hooks.redeem, "redeem"),
        (hooks.redeem_foreign, "redeem-foreign"),
        (hooks.on_event, "on-event"),
        (hooks.handle, "handle"),
        (hooks.top_up_bonus, "top-up-bonus"),
    ]
    .into_iter()
    .filter_map(|(exported, name)| exported.then_some(name))
    .collect();
    if names.is_empty() {
        "(none)".to_owned()
    } else {
        names.join(", ")
    }
}

/// Warns about a key file that every user of the host may read.
pub(crate) fn warn_if_readable_by_others(path: &Path) {
    if let Some(warning) = readable_by_others(path) {
        tracing::warn!("{warning}");
    }
}

/// A warning about a key file that every user of the host may read.
pub(crate) fn readable_by_others(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.permissions().mode() & 0o004 != 0
        {
            return Some(format!(
                "the key file {} is readable by every user of this host; make it 0640",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    None
}
