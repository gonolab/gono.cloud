# Repository layout

This repository is a monorepo: it holds the Gono Cloud server today, and the Gono client (sync
engine, desktop app, mobile apps) will move in once its rewrite starts. This document describes
the current layout, the planned one, and the rules that keep the two sides from getting in each
other's way.

## Current layout

```text
.
├── Cargo.toml              Cargo workspace: members, default-members, shared dependencies, lints
├── Cargo.lock              One lock file for the whole workspace
├── config.example.toml     Annotated server configuration
├── crates/
│   ├── client/
│   │   ├── account/        gono-account: the account client without iroh (discovery, device
│   │   │                   registration, the device key as a seed or a signing callback),
│   │   │                   for products that cannot take iroh; scripts/check-deps.sh checks
│   │   │                   what it brings in. Not in default-members
│   │   └── connect/        gono-connect: remote access for products (the one iroh
│   │                       configuration, gono-account's registration with iroh's key, the
│   │                       control channel client, iroh's address lookup through it). Not in
│   │                       default-members
│   ├── plugin-sdk/         gono-plugin-sdk: the Rust SDK of plugins (bindings of wit/, the
│   │                       export macros, the imports as functions); docs/plugins.md
│   ├── plugins/            Plugins, which the server's build compiles for wasm32-wasip2
│   │                       (crates/server/plugins/build.rs) and embeds as `builtin:<name>`
│   │                       when their manifest says so: the official channels wechat-pay
│   │                       (`builtin:wechat-pay`) and alipay (`builtin:alipay`), with their
│   │                       fixtures; test-plugin (`builtin:test`, embedded only with the
│   │                       `builtin-test` feature of gono-server-plugins, which its tests
│   │                       turn on) and test-product, which the host's tests drive;
│   │                       example-product and example-store (files)
│   ├── protocol/           gono-protocol: wire types shared by server and clients (today the
│   │                       connect protocol of docs/connect-protocol.md). Its default feature
│   │                       `iroh` checks device keys and signs and opens statements with
│   │                       iroh's keys; gono-account leaves it off
│   └── server/
│       ├── CHANGELOG.md    Changes of each server release
│       ├── bin/            gono-server: the `gono-cloud` binary (CLI, HTTP routing, Login Flow
│       │                   and admin UI pages with their templates and assets)
│       ├── core/           gono-server-core: configuration, the metadata store on SQLite or
│       │                   MySQL with its migrations (migrations/sqlite/ and
│       │                   migrations/mysql/, one file of each per version), users, app
│       │                   passwords, web sessions, rescan
│       ├── dav/            gono-server-dav: WebDAV file system on top of dav-server
│       ├── nextcloud/      gono-server-nextcloud: status, capabilities, OCS, chunked upload v2,
│       │                   Login Flow v2 documents, notify_push hub
│       ├── connect/        gono-server-connect: the device directory and the control channel of
│       │                   remote access (registration, presence, addresses, pairing, revocation)
│       ├── plugins/        gono-server-plugins: the plugin host (wasmtime, the imports, their
│       │                   limits, fixtures); its feature `runtime`, which the binary's
│       │                   feature `plugins` turns on, carries wasmtime
│       ├── relay/          gono-server-relay: the iroh relay through which devices reach each
│       │                   other, with its admission and counters
│       └── s3/             gono-server-s3: the S3-compatible API on s3s (buckets are folders of
│                           the users' trees; access keys, ACLs, multipart uploads)
├── wit/                    The WIT package gono:commerce of plugins (worlds `product` and
│                           `payment`)
├── templates/              Product templates T1 to T6 to copy (templates/README.md): a sample
│                           configuration, pages and an optional product plugin each. The
│                           plugins (templates/*/plugin) are workspace members, which the
│                           server's build also compiles for wasm32-wasip2 for the host's tests
├── packaging/
│   └── server/             Release archive contents (systemd unit, README), the
│                           install script, the packing script and the install test
├── acceptance/             Black-box HTTP acceptance suite, its own workspace (see its README)
├── docs/                   Operator and project documentation
└── .github/workflows/      ci.yml (checks, tests, install test) and release-server.yml
```

Server crates are named `gono-server-*` (the binary crate is plain `gono-server`), so that no
name is ambiguous once client crates that also speak WebDAV join the workspace. Until the
restructure they were `gono-core`, `gono-dav` and `gono-nextcloud` under `crates/core`,
`crates/dav` and `crates/nextcloud`, and the binary crate lived in `crates/server`.

## Planned layout

Nothing below exists yet. Each part is added when work on it starts; there are no placeholder
crates or directories.

```text
crates/
├── protocol/           as above; the sync engine's wire types join it
├── server/             as above
└── client/
    ├── account/        as above
    ├── connect/        as above
    ├── sync/           the sync engine
    └── ffi/            UniFFI bindings of the sync engine for the mobile apps
apps/
├── desktop/            Tauri 2 desktop app
├── android/            Android app
└── ios/                iOS app
```

`gono-protocol` holds the connect protocol, which the server, `gono-account` and `gono-connect`
share. The WebDAV and sync wire types stay where they are used until the client work starts.

## Rules

### Default builds stay server-only

The root `Cargo.toml` lists the server crates in `default-members`. Client crates and the
desktop app will be workspace members but stay out of that list, so a plain `cargo build` or
`cargo test` in the repository root never builds Tauri or needs a mobile toolchain. Build them
explicitly with `-p <crate>`, or everything with `--workspace`.

### CI runs what a change touches

Today every CI job runs on every push. Once client code exists, the jobs get path filters:

- Server jobs run when `crates/server/**` changes, client jobs when `crates/client/**` or
  `apps/**` changes.
- The iOS job runs on macOS runners, and only when `apps/ios/**` changes.
- A change to `crates/protocol/**` runs both the server and the client jobs.
- Changes to shared files (the root `Cargo.toml`, `Cargo.lock`, `.github/workflows/**`) run
  everything.

### Releases are tagged per component

Each component is versioned and released on its own, with a prefixed tag: `server-v1.0.0`,
`desktop-v0.1.0`, `android-v0.1.0`, `ios-v0.1.0`. The tags of the legacy implementation
(`v0.1.4` and older) stay as they are.

Each component keeps:

- its version: the server's is the workspace version in the root `Cargo.toml`; a client crate
  or app that is versioned differently sets its own;
- a changelog next to its code, `crates/server/CHANGELOG.md` for the server (later
  `apps/desktop/CHANGELOG.md` and so on), with a section per released version;
- its packaging files under `packaging/<component>/`;
- a release workflow of its own, `.github/workflows/release-<component>.yml`, that reacts only
  to its tags, checks that the tag matches the version, takes the release notes from the
  changelog and creates a draft release for a maintainer to publish.

GitHub marks one release of the repository as "latest", whatever the component. Install
scripts and documentation therefore name a component's release by its tag
(`releases/download/server-v1.0.0/...`), with one exception: the server's install script is
published under `https://gono.dev/cloud.server.sh`, which redirects to
`releases/latest/download/cloud.server.sh`. So "latest" must always be a server release:

- publish every server release (except prereleases) with "Set as the latest release";
- publish the releases of every other component without it (`gh release edit <tag>
  --latest=false`), or that link breaks.

### The protocol stays backward compatible

Server and clients are released independently, and users do not update them together:

- The server never removes or changes the meaning of anything a released client uses.
- New abilities are advertised through capabilities (the `gono_cloud` block of the OCS
  capabilities), and clients check for them before use.
- Old released clients are tested against the current server.

### The acceptance suite stays black-box

`acceptance/` talks to a running server over HTTP only. It has its own `[workspace]` and lock
file and never depends on a crate of this repository, including `gono-protocol`: shared types
would let a wire-format change slip through on both sides at once, while the suite's own
definitions catch it.

### The schema exists once per database

The server's metadata store runs on SQLite and on MySQL. Its schema is written twice, in
`crates/server/core/migrations/sqlite/` and `crates/server/core/migrations/mysql/`: every
version has a file of the same number and name in both, with the same tables, columns, keys and
cascades (`crates/server/core/tests/migrations.rs` checks that the versions match and pins
their checksums). Queries are written once for both wherever the dialects agree;
`gono_server_core::db` describes the rules. The tests run on SQLite by default and on MySQL
with `GONO_TEST_MYSQL_URL` (`acceptance/scripts/mysql-instance.sh` starts a local server; CI
runs the `mysql` job on MySQL 5.7.44 and 8.4: 5.7 ignores CHECK constraints, 8.0.16 and later
enforce them and refuse some that 5.7 takes).

### One lock file, with an escape hatch

All workspace members share one `Cargo.lock`, so server and client build against the same
dependency versions. If a dependency conflict between the server and the desktop app (Tauri)
cannot be resolved, `apps/desktop` gets its own `[workspace]` and lock file, the way
`acceptance/` already has, instead of holding back the rest of the workspace.

### Minimum Rust version

`rust-version` is set once for the workspace (`[workspace.package]` in the root `Cargo.toml`).
When it has to go up, it is raised to the newest stable release of the time, and CI builds with
the latest stable release only: there is no separate job for the minimum version. A crate that
needs a newer compiler than the rest, for example because of Tauri or UniFFI, overrides
`rust-version` in its own manifest instead of raising it for everyone.
