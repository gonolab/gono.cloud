//! Plugins embedded in the binary (`builtin:<name>`, D9).
//!
//! The build script compiles every crate of `crates/plugins/*` for `wasm32-wasip2` and embeds
//! those whose manifest names them in `[package.metadata.gono] builtin = "<name>"`. Without the
//! `runtime` feature nothing is built or embedded; `builtin:test`, the host's test plugin, only
//! with the `builtin-test` feature, which this crate's tests turn on and the server never does.

include!(concat!(env!("OUT_DIR"), "/builtin.rs"));

/// The component of a built-in plugin.
pub fn get(name: &str) -> Option<&'static [u8]> {
    BUILTIN
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, bytes)| *bytes)
}

/// The names of the built-in plugins.
pub fn names() -> Vec<&'static str> {
    BUILTIN.iter().map(|(name, _)| *name).collect()
}
