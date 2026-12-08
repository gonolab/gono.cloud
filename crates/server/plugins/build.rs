//! Builds the plugins of `crates/plugins/*` and of the templates (`templates/*/plugin`) for
//! `wasm32-wasip2` and embeds the built-in ones (`[package.metadata.gono] builtin = "<name>"`)
//! into `$OUT_DIR/builtin.rs` (D9).
//!
//! Only with the `runtime` feature; without it nothing is built and nothing embedded. Each
//! plugin is built by a cargo of its own (so the features of one never reach another) into
//! `target/plugins-wasm`, in release mode: the components are small and fast that way, and the
//! host's own profile does not matter to them. Tests find every built plugin, built-in or not,
//! through `GONO_PLUGIN_WASM_<CRATE>` (the crate's name in upper case, `-` as `_`). The test
//! plugin is built always but embedded as `builtin:test` only with the `builtin-test` feature,
//! which this crate's tests turn on and the server never does.

use std::env;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let manifest =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let root = manifest.join("../../..");
    let mut plugin_dirs: Vec<PathBuf> = std::fs::read_dir(root.join("crates/plugins"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    plugin_dirs.extend(
        std::fs::read_dir(root.join("templates"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().join("plugin")),
    );

    let mut source = String::from(
        "/// The built-in plugins: name and component.\npub static BUILTIN: &[(&str, &[u8])] = &[\n",
    );
    if env::var_os("CARGO_FEATURE_RUNTIME").is_some() {
        for dir in [
            "crates/plugins",
            "crates/plugin-sdk/src",
            "templates",
            "wit",
        ] {
            println!("cargo::rerun-if-changed={}", root.join(dir).display());
        }
        println!(
            "cargo::rerun-if-changed={}",
            root.join("crates/plugin-sdk/Cargo.toml").display()
        );
        println!(
            "cargo::rerun-if-changed={}",
            root.join("Cargo.lock").display()
        );

        let target_dir = root.join("target/plugins-wasm");
        let embed_test = env::var_os("CARGO_FEATURE_BUILTIN_TEST").is_some();
        for (package, builtin) in plugins(&plugin_dirs) {
            let wasm = build(&root, &target_dir, &package);
            let variable = format!(
                "GONO_PLUGIN_WASM_{}",
                package.to_uppercase().replace('-', "_")
            );
            println!("cargo::rustc-env={variable}={}", wasm.display());
            if let Some(name) = builtin.filter(|name| name != "test" || embed_test) {
                writeln!(
                    source,
                    "    ({name:?}, include_bytes!({:?})),",
                    wasm.display().to_string()
                )
                .unwrap();
            }
        }
    }
    source.push_str("];\n");
    std::fs::write(out.join("builtin.rs"), source).expect("write builtin.rs");
}

/// The plugin crates in `dirs`: package name, and the built-in name if any.
fn plugins(dirs: &[PathBuf]) -> Vec<(String, Option<String>)> {
    let mut plugins = Vec::new();
    for dir in dirs {
        let manifest = dir.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let table: toml::Table = text
            .parse()
            .unwrap_or_else(|error| panic!("{}: {error}", manifest.display()));
        let package = table.get("package").and_then(|p| p.as_table());
        let Some(name) = package.and_then(|p| p.get("name")).and_then(|n| n.as_str()) else {
            continue;
        };
        let builtin = package
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("gono"))
            .and_then(|g| g.get("builtin"))
            .and_then(|b| b.as_str())
            .map(str::to_owned);
        plugins.push((name.to_owned(), builtin));
    }
    plugins.sort();
    plugins
}

/// Builds one plugin crate and returns its component.
fn build(root: &Path, target_dir: &Path, package: &str) -> PathBuf {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(root)
        .args([
            "build",
            "--quiet",
            "--release",
            "--target",
            "wasm32-wasip2",
            "--package",
            package,
        ])
        .arg("--target-dir")
        .arg(target_dir);
    // The host's flags and settings are not the plugin's.
    for variable in [
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET",
        "RUSTC_WORKSPACE_WRAPPER",
    ] {
        command.env_remove(variable);
    }
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("cannot run cargo to build the plugin {package}: {error}"));
    if !status.success() {
        panic!(
            "building the plugin {package} for wasm32-wasip2 failed (is the target installed? \
             rustup target add wasm32-wasip2)"
        );
    }
    let wasm = target_dir
        .join("wasm32-wasip2/release")
        .join(format!("{}.wasm", package.replace('-', "_")));
    assert!(
        wasm.is_file(),
        "{} is missing after the build",
        wasm.display()
    );
    wasm
}
