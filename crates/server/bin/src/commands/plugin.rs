//! `gono-cloud plugin check | test | reload`.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use gono_server_core::plugin_store;
use gono_server_plugins::fixture::{self, Fixture};
use gono_server_plugins::services::{NoNetwork, Services, SystemClock};
use gono_server_plugins::{Host, Inspection, Plugin, Source, Spec};

use super::{load_config, open_database};
use crate::cli::PluginCommand;

pub async fn run(config_path: &Path, command: PluginCommand) -> anyhow::Result<()> {
    match command {
        PluginCommand::Check { plugin } => check(&plugin).await,
        PluginCommand::Test { plugin, fixture } => test(&plugin, &fixture).await,
        PluginCommand::Reload => reload(config_path).await,
    }
}

/// A host for trying plugins out: a store in memory, no network.
pub(crate) fn bare_host() -> anyhow::Result<Host> {
    Ok(Host::new(Services::isolated(
        Arc::new(SystemClock),
        Arc::new(NoNetwork),
    ))?)
}

fn plugin_ref(text: &str) -> anyhow::Result<gono_server_core::plugin_config::PluginRef> {
    gono_server_plugins::plugin_argument(text)
        .with_context(|| format!("`{text}` is neither a file nor builtin:<name>"))
}

fn print(inspection: &Inspection) {
    let list = |names: &[String]| {
        if names.is_empty() {
            "(none)".to_owned()
        } else {
            names.join("\n            ")
        }
    };
    println!("world:      {}", inspection.world);
    println!("version:    gono:commerce@{}", inspection.version);
    println!("sha256:     {}", inspection.sha256);
    println!("size:       {} bytes", inspection.size);
    println!("exports:    {}", list(&inspection.exports));
    println!("imports:    {}", list(&inspection.imports));
    if !inspection.trapping_imports.is_empty() {
        println!("trapping:   {}", list(&inspection.trapping_imports));
        println!("            (imports the host does not provide: calling them fails the call)");
    }
}

async fn check(text: &str) -> anyhow::Result<()> {
    let source_ref = plugin_ref(text)?;
    let host = bare_host()?;
    let source = Source::read(&source_ref)?;
    let inspection = host.inspect(&source).await?;
    println!("{source_ref}");
    print(&inspection);
    // Load it as the server would, without keys or settings: links its imports and checks the
    // types of its exports.
    let mut spec = Spec::bare("check", inspection.world, source_ref.clone());
    spec.sha256 = Some(source.sha256.clone());
    let loaded = host.load(&spec).await?;
    if let Plugin::Product(plugin) = &loaded.plugin {
        // What the server calls: the hooks exported, or those `hooks.implemented` lists.
        println!("hooks:      {}", crate::plugins::exports(plugin.hooks()));
    }
    println!();
    println!("Loads as a {} plugin.", inspection.world);
    if !source.builtin {
        println!(
            "Pin it in the configuration with plugin_sha256 = \"{}\".",
            source.sha256
        );
    }
    Ok(())
}

async fn test(text: &str, fixture_path: &Path) -> anyhow::Result<()> {
    let source_ref = plugin_ref(text)?;
    let json = std::fs::read_to_string(fixture_path)
        .with_context(|| format!("read {}", fixture_path.display()))?;
    let fixture: Fixture = serde_json::from_str(&json)
        .with_context(|| format!("read the fixture {}", fixture_path.display()))?;
    let base_dir = fixture_path.parent().unwrap_or(Path::new("."));
    let outcomes = fixture::run(&source_ref, &fixture, base_dir).await?;
    let mut failed = 0;
    for (index, outcome) in outcomes.iter().enumerate() {
        let verdict = match outcome.matched {
            Some(true) => "ok",
            Some(false) => {
                failed += 1;
                "DIFFERS"
            }
            None => "-",
        };
        println!(
            "{}. {} [{verdict}]\n   {}",
            index + 1,
            outcome.call,
            serde_json::to_string(&outcome.output)?
        );
        if outcome.matched == Some(false)
            && let Some(expected) = &fixture.calls[index].expect
        {
            println!("   expected: {}", serde_json::to_string(expected)?);
        }
    }
    if failed > 0 {
        bail!(
            "{failed} of {} calls returned what their fixture did not expect",
            outcomes.len()
        );
    }
    println!("{} calls, all as expected.", outcomes.len());
    Ok(())
}

async fn reload(config_path: &Path) -> anyhow::Result<()> {
    // Check the plugins first: a server that cannot load them keeps its old ones anyway, but
    // this says why here.
    let config = load_config(config_path)?;
    let set = crate::plugins::load(&bare_host()?, &config).await?;
    for ((world, id), inspection) in &set.inspections {
        println!(
            "{world} {id}: {} ({})",
            inspection.sha256, inspection.version
        );
    }
    let (_, pool) = open_database(config_path).await?;
    plugin_store::request_reload(&pool).await?;
    pool.close().await;
    println!("Asked the running server to reload its plugins; it does within 5 seconds.");
    Ok(())
}
