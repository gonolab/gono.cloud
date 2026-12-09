//! Write Gono Cloud plugins in Rust.
//!
//! A plugin is a WebAssembly component of the WIT package `gono:commerce@1.0.0` (`wit/` in the
//! repository): a **product** plugin (`[products.<slug>] plugin`) or a **payment** plugin
//! (`[payments.<id>] plugin`). This crate generates the bindings with `wit-bindgen`, gives
//! every export a default, and adds helpers for what plugins do often: settings, amounts,
//! forms, times, Base64 and hex. `docs/plugins.md` explains the rest.
//!
//! ```toml
//! [lib]
//! crate-type = ["cdylib"]
//!
//! [dependencies]
//! # The tag of the server release the plugin is for; `features`: "payment" or "product".
//! gono-plugin-sdk = { git = "https://github.com/gonolab/gono.cloud", tag = "server-vX.Y.Z", features = ["product"] }
//! ```
//!
//! ```ignore
//! use gono_plugin_sdk::product::{Product, Request, Response};
//!
//! struct Plugin;
//!
//! impl Product for Plugin {
//!     fn handle(request: Request) -> Response {
//!         // ...
//!     }
//! }
//!
//! // The hooks it implements: the server calls only those (all of them without the list).
//! gono_plugin_sdk::export_product!(Plugin, hooks: [handle]);
//! ```
//!
//! Build with `cargo build --release --target wasm32-wasip2`; the component is
//! `target/wasm32-wasip2/release/<crate>.wasm`. `gono-cloud plugin check` shows what it
//! exports and its SHA-256, and `gono-cloud plugin test` calls it with recorded inputs.
//!
//! The imports (`context`, `log`, `clock`, `random`, `http`, `crypto`, `store`, and for
//! product plugins `accounts` and `commerce`, for payment plugins `wechat`) are the modules of
//! the same names. They exist only inside the server: in a native build (`cargo test`) calling
//! one panics, so test helpers of your own natively and the plugin with `gono-cloud plugin
//! test`.

#![allow(unsafe_code)] // The bindings `wit-bindgen` generates.

// The generated bindings name this crate by its path, as they do in the plugins that use it.
extern crate self as gono_plugin_sdk;

// Generated code, outside the workspace's lints.
#[allow(clippy::all, clippy::mem_forget)]
mod base {
    wit_bindgen::generate!({
        path: "../../wit",
        world: "base",
        additional_derives: [PartialEq, Eq],
        runtime_path: "::gono_plugin_sdk::__private::wit_bindgen::rt",
        bitflags_path: "::gono_plugin_sdk::__private::wit_bindgen::rt::bitflags",
    });
}

pub use base::gono::commerce::{clock, context, crypto, http, log, random, store, types};

#[cfg(feature = "payment")]
pub mod payment;
#[cfg(feature = "product")]
pub mod product;

pub mod encoding;
pub mod form;
pub mod money;
pub mod time;

#[doc(hidden)]
pub mod __private {
    pub use wit_bindgen;
}

/// The plugin's settings (`[payments.<id>.settings]` and the like) read into `T`.
pub fn settings<T: serde::de::DeserializeOwned>() -> Result<T, serde_json::Error> {
    serde_json::from_str(&context::settings())
}

/// The current time in UNIX seconds.
pub fn now() -> i64 {
    clock::now().seconds
}

/// Writes a debug message to the server log: `debug!("order {}", number)`.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {
        $crate::log::log($crate::log::Level::Debug, &::std::format!($($arg)*))
    };
}

/// Writes an informational message to the server log.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::log::log($crate::log::Level::Info, &::std::format!($($arg)*))
    };
}

/// Writes a warning to the server log.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        $crate::log::log($crate::log::Level::Warn, &::std::format!($($arg)*))
    };
}

/// Writes an error to the server log.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        $crate::log::log($crate::log::Level::Error, &::std::format!($($arg)*))
    };
}
