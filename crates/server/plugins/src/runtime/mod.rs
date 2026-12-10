//! The host with wasmtime: the engine, the linkers of both worlds, loading, and calls.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Semaphore;
use wasmtime::component::{Component, HasSelf, Instance, InstancePre, Linker};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, Store, UpdateDeadline,
};

pub(crate) mod bindings;
mod calls;
mod crypto;
pub mod http;
mod imports;

use crate::services::Services;
use crate::{
    CallError, DEADLINE_SECONDS, Inspection, LoadError, Loaded, MEMORY_BYTES, Source, Spec,
    WIT_VERSION, World,
};
use imports::{Deadline, Output, Shared, State};

/// The most calls that run at once, over all plugins: the size of the instance pool.
const CONCURRENCY: u32 = 32;

/// How often the epoch ticks: the granularity of deadlines.
const TICK: Duration = Duration::from_millis(50);

/// How long past its deadline a call stuck in the host (where epochs cannot stop it) runs.
const GRACE: Duration = Duration::from_secs(1);

/// The interfaces of `gono:commerce` each world exports, and those it may import.
const PRODUCT_EXPORTS: [&str; 9] = [
    "hooks",
    "may-buy",
    "adjust-grant",
    "licence-claims",
    "redeem",
    "redeem-foreign",
    "on-event",
    "handle",
    "top-up-bonus",
];
const PAYMENT_EXPORTS: [&str; 3] = ["channel", "receipts", "mandates"];
const BASE_IMPORTS: [&str; 8] = [
    "types", "context", "log", "clock", "random", "http", "crypto", "store",
];
const PRODUCT_IMPORTS: [&str; 4] = ["product-types", "events", "accounts", "commerce"];
const PAYMENT_IMPORTS: [&str; 2] = ["payment-types", "wechat"];

/// The plugin host: one wasmtime engine for every plugin, with a pool of instances and a
/// ticking epoch. Cheap to share; loading a plugin twice compiles it once.
#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

struct Inner {
    engine: Engine,
    product: Linker<State>,
    payment: Linker<State>,
    services: Services,
    permits: Arc<Semaphore>,
    compiled: Mutex<HashMap<String, Component>>,
}

fn config(pooling: bool) -> Config {
    let mut config = Config::new();
    config.epoch_interruption(true);
    // Memories of at most MEMORY_BYTES: reserve no more than that, and check bounds explicitly
    // rather than reserving 4 GiB per memory.
    config.memory_reservation(MEMORY_BYTES as u64);
    config.memory_reservation_for_growth(0);
    config.memory_guard_size(64 << 10);
    if pooling {
        let mut pool = PoolingAllocationConfig::new();
        pool.total_component_instances(CONCURRENCY)
            .total_core_instances(CONCURRENCY * 16)
            .total_memories(CONCURRENCY * 2)
            .total_tables(CONCURRENCY * 16)
            .total_stacks(CONCURRENCY)
            .max_memory_size(MEMORY_BYTES);
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    }
    config
}

fn engine() -> Result<Engine, LoadError> {
    match Engine::new(&config(true)) {
        Ok(engine) => Ok(engine),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "cannot set up the pool of plugin instances; allocating them on demand");
            Engine::new(&config(false)).map_err(|error| LoadError::Compile(format!("{error:#}")))
        }
    }
}

/// Ticks the epoch of `engine` until the engine is gone.
fn tick(engine: &Engine) {
    let weak = engine.weak();
    let spawned = std::thread::Builder::new()
        .name("gono-plugin-epoch".into())
        .spawn(move || {
            while let Some(engine) = weak.upgrade() {
                engine.increment_epoch();
                drop(engine);
                std::thread::sleep(TICK);
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "cannot start the epoch thread of plugins; their calls will not time out");
    }
}

fn linker(engine: &Engine, world: World) -> wasmtime::Result<Linker<State>> {
    use bindings::gono::commerce as g;
    use wasmtime_wasi::cli::{WasiCli, WasiCliView};
    use wasmtime_wasi::p2::bindings::cli;

    let mut linker = Linker::new(engine);
    // WASI as Rust's standard library imports it: streams, clocks, random, standard input
    // and output, an empty environment, `exit`. No files or sockets: their imports trap.
    wasmtime_wasi::p2::add_to_linker_proxy_interfaces_async(&mut linker)?;
    let l = &mut linker;
    cli::environment::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::exit::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::terminal_input::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::terminal_output::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::terminal_stdin::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::terminal_stdout::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;
    cli::terminal_stderr::add_to_linker::<State, WasiCli>(l, <State as WasiCliView>::cli)?;

    crate::types::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::context::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::log::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::clock::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::random::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::http::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::crypto::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    g::store::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
    match world {
        World::Product => {
            crate::product_types::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
            crate::events::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
            g::accounts::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
            g::commerce::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
        }
        World::Payment => {
            crate::payment_types::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
            g::wechat::add_to_linker::<State, HasSelf<State>>(l, |s| s)?;
        }
    }
    Ok(linker)
}

/// An interface name split up: `gono:commerce/channel@1.0.0`.
struct Name<'a> {
    package: &'a str,
    interface: &'a str,
    version: Option<&'a str>,
}

fn split(name: &str) -> Option<Name<'_>> {
    let (package, rest) = name.split_once('/')?;
    let (interface, version) = match rest.split_once('@') {
        Some((interface, version)) => (interface, Some(version)),
        None => (rest, None),
    };
    Some(Name {
        package,
        interface,
        version,
    })
}

/// Whether the host serves `version` of `gono:commerce`: `1.x` with `x` up to its own minor.
fn served(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    matches!(
        (parts.next(), parts.next()),
        (Some(Some(major)), Some(Some(minor))) if major == WIT_VERSION.0 && minor <= WIT_VERSION.1
    )
}

fn inspect(
    engine: &Engine,
    component: &Component,
    source: &Source,
) -> Result<Inspection, LoadError> {
    let ty = component.component_type();
    let exports: Vec<String> = ty
        .exports(engine)
        .map(|(name, _)| name.to_owned())
        .collect();
    let imports: Vec<String> = ty
        .imports(engine)
        .map(|(name, _)| name.to_owned())
        .collect();

    let mut world = None;
    let mut version = None;
    for name in exports.iter().filter_map(|name| split(name)) {
        if name.package != "gono:commerce" {
            continue;
        }
        // A later version first: its interfaces may be ones this server does not know.
        let found_version = name.version.unwrap_or("").to_owned();
        if !served(&found_version) {
            return Err(LoadError::Version {
                found: found_version,
            });
        }
        let found = if PRODUCT_EXPORTS.contains(&name.interface) {
            World::Product
        } else if PAYMENT_EXPORTS.contains(&name.interface) {
            World::Payment
        } else {
            return Err(LoadError::Invalid(format!(
                "it exports gono:commerce/{}, which no world has",
                name.interface
            )));
        };
        if world.is_some_and(|world| world != found) {
            return Err(LoadError::Invalid(
                "it exports interfaces of both worlds".into(),
            ));
        }
        world = Some(found);
        version = Some(found_version);
    }
    let (Some(world), Some(version)) = (world, version) else {
        return Err(LoadError::Invalid(
            "it exports no interface of gono:commerce".into(),
        ));
    };
    if world == World::Payment
        && !exports
            .iter()
            .any(|name| name.starts_with("gono:commerce/channel@"))
    {
        return Err(LoadError::Invalid(
            "a payment plugin without the `channel` export".into(),
        ));
    }

    let mut trapping_imports = Vec::new();
    for full in &imports {
        let Some(name) = split(full) else {
            return Err(LoadError::Invalid(format!(
                "it imports `{full}`, which the host does not provide"
            )));
        };
        match name.package {
            "gono:commerce" => {
                let allowed = BASE_IMPORTS.contains(&name.interface)
                    || match world {
                        World::Product => PRODUCT_IMPORTS.contains(&name.interface),
                        World::Payment => PAYMENT_IMPORTS.contains(&name.interface),
                    };
                if !allowed {
                    return Err(LoadError::Invalid(format!(
                        "a {world} plugin cannot import {full}"
                    )));
                }
                if !name.version.is_some_and(served) {
                    return Err(LoadError::Version {
                        found: name.version.unwrap_or("").to_owned(),
                    });
                }
            }
            "wasi:io" | "wasi:clocks" | "wasi:random" => {}
            "wasi:cli" if !matches!(name.interface, "run") => {}
            package if package.starts_with("wasi:") => trapping_imports.push(full.clone()),
            _ => {
                return Err(LoadError::Invalid(format!(
                    "it imports `{full}`, which the host does not provide"
                )));
            }
        }
    }

    Ok(Inspection {
        sha256: source.sha256.clone(),
        size: source.bytes.len(),
        world,
        version,
        exports,
        imports,
        trapping_imports,
    })
}

/// What a failed `Component::new` means. wasmtime publishes the code it compiled by making
/// its memory executable; when the system refuses (wasmtime's "unable to" or "failed to make
/// memory executable"), the plugin is not at fault. Anything else is a component that does not
/// validate or compile.
fn compile_error(error: &wasmtime::Error) -> LoadError {
    let refused = error
        .chain()
        .any(|cause| cause.to_string().contains("make memory executable"));
    let text = format!("{error:#}");
    if refused {
        LoadError::NotExecutable(text)
    } else {
        LoadError::Invalid(text)
    }
}

impl Host {
    /// Sets up the engine. Fails only when wasmtime cannot run on this machine.
    pub fn new(services: Services) -> Result<Host, LoadError> {
        let engine = engine()?;
        tick(&engine);
        let link = |world| {
            linker(&engine, world).map_err(|error| LoadError::Compile(format!("{error:#}")))
        };
        Ok(Host {
            inner: Arc::new(Inner {
                product: link(World::Product)?,
                payment: link(World::Payment)?,
                engine,
                services,
                permits: Arc::new(Semaphore::new(CONCURRENCY as usize)),
                compiled: Mutex::new(HashMap::new()),
            }),
        })
    }

    async fn compile(&self, source: &Source) -> Result<Component, LoadError> {
        if let Some(component) = self
            .inner
            .compiled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&source.sha256)
        {
            return Ok(component.clone());
        }
        // A component starts with the magic and the version of the component layer; a core
        // module (wasm32-wasip1, wasm32-unknown-unknown) with that of the core layer.
        match source.bytes.get(..8) {
            Some([0, b'a', b's', b'm', _, _, 1, 0]) => {}
            Some([0, b'a', b's', b'm', 1, 0, 0, 0]) => {
                return Err(LoadError::Invalid(
                    "a core WebAssembly module, not a component: build it for wasm32-wasip2".into(),
                ));
            }
            _ => return Err(LoadError::Invalid("not a WebAssembly component".into())),
        }
        let engine = self.inner.engine.clone();
        let bytes = source.bytes.clone();
        let component = tokio::task::spawn_blocking(move || Component::new(&engine, &bytes))
            .await
            .map_err(|error| LoadError::Compile(error.to_string()))?
            .map_err(|error| compile_error(&error))?;
        self.inner
            .compiled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.sha256.clone(), component.clone());
        Ok(component)
    }

    /// What a component is, without loading it as a plugin.
    pub async fn inspect(&self, source: &Source) -> Result<Inspection, LoadError> {
        let component = self.compile(source).await?;
        inspect(&self.inner.engine, &component, source)
    }

    /// Loads a plugin: reads it and checks its pin, compiles it, checks its world, version and
    /// imports, reads its keys, and instantiates it once to check its exports' types.
    pub async fn load(&self, spec: &Spec) -> Result<Loaded, LoadError> {
        let source = Source::read_pinned(&spec.source, spec.sha256.as_deref())?;
        let component = self.compile(&source).await?;
        let inspection = inspect(&self.inner.engine, &component, &source)?;
        if inspection.world != spec.world {
            return Err(LoadError::WrongWorld {
                expected: spec.world,
                found: inspection.world,
            });
        }
        let keys = crypto::Keys::load(&spec.keys)?;
        let mut linker = match spec.world {
            World::Product => self.inner.product.clone(),
            World::Payment => self.inner.payment.clone(),
        };
        let link_error = |error: wasmtime::Error| LoadError::Compile(format!("{error:#}"));
        linker
            .define_unknown_imports_as_traps(&component)
            .map_err(link_error)?;
        let pre = linker.instantiate_pre(&component).map_err(link_error)?;
        let shared = Arc::new(Shared {
            id: spec.id.clone(),
            world: spec.world,
            settings: spec.settings.to_string(),
            base_url: spec.base_url.clone(),
            http_hosts: spec.http_hosts.clone(),
            keys,
            owner: gono_server_core::plugin_store::owner(spec.world.as_str(), &spec.id),
            allow_grant: spec.allow_grant,
            wechat: spec.wechat,
        });
        let wasm = Arc::new(Wasm {
            inner: self.inner.clone(),
            shared,
            pre,
        });
        let plugin = calls::plugin(wasm, &inspection).await?;
        Ok(Loaded { plugin, inspection })
    }
}

/// A loaded component and what its calls need.
pub(crate) struct Wasm {
    inner: Arc<Inner>,
    shared: Arc<Shared>,
    pre: InstancePre<State>,
}

/// The work of one call: given the store and the instance, call an export and hand the store
/// back.
pub(crate) type Work<'a, R> =
    Pin<Box<dyn Future<Output = (Store<State>, wasmtime::Result<R>)> + Send + 'a>>;

impl Wasm {
    /// Runs `work` on a fresh instance, with the call's deadline and memory limit. `export`
    /// names the call in logs.
    pub(crate) async fn call<'a, R: Send + 'a>(
        &'a self,
        export: &'static str,
        work: impl FnOnce(Store<State>, Instance) -> Work<'a, R> + Send + 'a,
    ) -> Result<R, CallError> {
        let Ok(Ok(permit)) = tokio::time::timeout(
            Duration::from_secs(DEADLINE_SECONDS),
            self.inner.permits.clone().acquire_owned(),
        )
        .await
        else {
            tracing::warn!(plugin = %self.shared.id, export, "plugin call refused: too many calls at once");
            return Err(CallError::Busy);
        };

        let deadline = Arc::new(Deadline::new());
        let output = Output::default();
        let mut store = Store::new(
            &self.inner.engine,
            State::new(
                self.shared.clone(),
                self.inner.services.clone(),
                deadline.clone(),
                output.clone(),
            ),
        );
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|mut context| {
            if context.data().deadline.expired() {
                context.data_mut().timed_out = true;
                Err(wasmtime::Trap::Interrupt.into())
            } else {
                Ok(UpdateDeadline::Yield(1))
            }
        });

        let pre = &self.pre;
        let run = async move {
            match pre.instantiate_async(&mut store).await {
                Ok(instance) => work(store, instance).await,
                Err(error) => (store, Err(error)),
            }
        };
        let outcome = tokio::select! {
            outcome = run => Some(outcome),
            () = deadline.watch(GRACE) => None,
        };
        drop(permit);

        let output = output.text();
        let plugin = &self.shared.id;
        let world = self.shared.world.as_str();
        if !output.is_empty() {
            tracing::debug!(target: "gono::plugin", plugin, world, export, "output: {}", output.trim_end());
        }
        let error = match outcome {
            Some((_, Ok(value))) => return Ok(value),
            Some((store, Err(error))) => {
                let state = store.data();
                if state.timed_out {
                    CallError::Timeout(deadline.limit().as_secs())
                } else if let Some(message) = &state.host_error {
                    CallError::Host(message.clone())
                } else {
                    let mut message = format!("{error:#}");
                    let tail = output.trim_end();
                    if !tail.is_empty() {
                        let start = tail.len().saturating_sub(1024);
                        let start = (start..tail.len())
                            .find(|&i| tail.is_char_boundary(i))
                            .unwrap_or(0);
                        message.push_str("\noutput: ");
                        message.push_str(&tail[start..]);
                    }
                    CallError::Trap(message)
                }
            }
            None => CallError::Timeout(deadline.limit().as_secs()),
        };
        tracing::warn!(target: "gono::plugin", plugin, world, export, error = %error, "plugin call failed");
        Err(error)
    }

    /// Instantiates the plugin once and runs `check` on it: checks the types of its exports
    /// against the host's and asks what it says of itself (`hooks.implemented`). A trap or an
    /// error is a load error.
    pub(crate) async fn trial<'a, R: Send + 'a>(
        &'a self,
        check: impl FnOnce(Store<State>, Instance) -> Work<'a, R> + Send + 'a,
    ) -> Result<R, LoadError> {
        let state = State::new(
            self.shared.clone(),
            self.inner.services.clone(),
            Arc::new(Deadline::new()),
            Output::default(),
        );
        let mut store = Store::new(&self.inner.engine, state);
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|context| {
            if context.data().deadline.expired() {
                Err(wasmtime::Trap::Interrupt.into())
            } else {
                Ok(UpdateDeadline::Yield(1))
            }
        });
        let instance = self
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|error| LoadError::Compile(format!("{error:#}")))?;
        let (_, result) = check(store, instance).await;
        result.map_err(|error| LoadError::Invalid(format!("{error:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_that_refuses_executable_memory_is_not_the_plugins_fault() {
        // As wasmtime reports an mprotect that systemd's MemoryDenyWriteExecute refused.
        let refused = wasmtime::Error::msg("Operation not permitted (os error 1)")
            .context("failed to make memory executable")
            .context("unable to make memory executable");
        let error = compile_error(&refused);
        assert!(matches!(error, LoadError::NotExecutable(_)), "{error}");
        let text = error.to_string();
        assert!(text.contains("MemoryDenyWriteExecute"), "{text}");
        assert!(text.contains("Operation not permitted"), "{text}");
        assert!(!text.contains("not a plugin"), "{text}");

        // A component that does not validate is still the plugin's.
        let invalid =
            wasmtime::Error::msg("type mismatch: expected i32").context("invalid component");
        assert!(matches!(compile_error(&invalid), LoadError::Invalid(_)));
    }
}
