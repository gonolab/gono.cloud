//! The server's plugins (`[payments.*]`): loaded before the server listens, and loaded again
//! when `gono-cloud plugin reload` asks (it counts up a setting that this module polls) or on
//! SIGHUP. A reload re-reads the `[payments.*]` tables of the configuration file and replaces
//! every plugin at once, or none: when one of them does not load, the old ones stay.
//!
//! Nothing calls the plugins yet; the engine's payment routes and product hooks will, through
//! `AppState::plugins`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use gono_server_core::{Config, db::Pool, plugin_store};
use gono_server_plugins::{Host, Plugins, Set, services::Services};

/// How often `serve` looks whether `plugin reload` asked for a reload.
const POLL: Duration = Duration::from_secs(5);

/// The plugin host of the server: the store in the database, HTTPS to the internet.
pub(crate) fn host(pool: &Pool) -> anyhow::Result<Host> {
    let internet = gono_server_plugins::internet().map_err(anyhow::Error::msg)?;
    Ok(Host::new(Services::server(pool.clone(), internet))?)
}

/// Loads every plugin of `config`, or fails naming each one that did not load.
pub(crate) async fn load(host: &Host, config: &Config) -> anyhow::Result<Set> {
    for payment in config.payments.values() {
        for path in payment.keys.values() {
            warn_if_readable_by_others(path);
        }
    }
    let base_url = config.server.base_url.as_str().trim_end_matches('/');
    match gono_server_plugins::load_payments(host, &config.payments, base_url).await {
        Ok(set) => Ok(set),
        Err(errors) => {
            let list: Vec<String> = errors
                .iter()
                .map(|(id, error)| format!("[payments.{id}]: {error}"))
                .collect();
            bail!("plugins did not load:\n  {}", list.join("\n  "))
        }
    }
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

/// Loads the plugins of `config` and keeps them current. Fails when one does not load: a
/// server must not run without a payment channel its configuration names.
pub(crate) async fn start(
    config: &Config,
    config_path: PathBuf,
    pool: &Pool,
) -> anyhow::Result<(Arc<Plugins>, tokio::task::JoinHandle<()>)> {
    let host = if config.payments.is_empty() {
        None
    } else {
        let host = host(pool)?;
        let set = load(&host, config).await?;
        describe(&set);
        Some((host, set))
    };
    let (host, set) = match host {
        Some((host, set)) => (Some(host), set),
        None => (None, Set::default()),
    };
    let plugins = Arc::new(Plugins::new(set));
    let task = tokio::spawn(keep_current(
        host,
        Arc::clone(&plugins),
        config_path,
        pool.clone(),
    ));
    Ok((plugins, task))
}

/// Reloads the plugins whenever a reload is asked for.
async fn keep_current(
    mut host: Option<Host>,
    plugins: Arc<Plugins>,
    config_path: PathBuf,
    pool: Pool,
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
        match reload(&mut host, &config_path, &pool).await {
            Ok(set) => {
                describe(&set);
                plugins.replace(set);
                tracing::info!("plugins reloaded");
            }
            Err(err) => tracing::error!("{err:#}; the plugins stay as they were"),
        }
    }
}

async fn reload(host: &mut Option<Host>, config_path: &Path, pool: &Pool) -> anyhow::Result<Set> {
    let config = Config::load(config_path)?;
    if config.payments.is_empty() {
        return Ok(Set::default());
    }
    if host.is_none() {
        *host = Some(self::host(pool)?);
    }
    let host = host.as_ref().expect("the host was just set");
    load(host, &config).await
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
