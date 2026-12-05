//! `gono-cloud licence ...`: the licence key of `[licence]`.

use std::path::Path;

use anyhow::{Context as _, bail};
use gono_server_core::{config::LicenceConfig, licence::LicenceKey};

use super::load_config;
use crate::cli::LicenceCommand;

/// Runs one `licence` subcommand. Neither needs the database.
pub fn run(config_path: &Path, command: LicenceCommand) -> anyhow::Result<()> {
    let config = load_config(config_path)?;
    let Some(licence) = &config.licence else {
        bail!(
            "{} has no [licence] table: add one with `key_id` (for example \"cloud-2026-12\") \
             and run this again",
            config_path.display()
        );
    };
    match command {
        LicenceCommand::Keygen => keygen(config_path, licence),
        LicenceCommand::PublicKey => {
            let key = load(licence)?.with_context(|| {
                format!(
                    "licence.key_file {} does not exist: make it with `gono-cloud licence keygen`",
                    licence.key_file.display()
                )
            })?;
            print_key(&key);
            Ok(())
        }
    }
}

fn load(licence: &LicenceConfig) -> anyhow::Result<Option<LicenceKey>> {
    LicenceKey::load(&licence.key_file, &licence.key_id)
        .with_context(|| format!("read licence.key_file {}", licence.key_file.display()))
}

fn keygen(config_path: &Path, licence: &LicenceConfig) -> anyhow::Result<()> {
    let path = &licence.key_file;
    let created = LicenceKey::create(path)
        .with_context(|| format!("create licence.key_file {}", path.display()))?;
    if !created {
        bail!(
            "licence.key_file {} exists already, and a licence key is never replaced: products \
             trust it by its ID. `gono-cloud licence public-key` prints it; a new key needs a new \
             key_id and key_file",
            path.display()
        );
    }
    share_group_with(path, config_path);
    let key = load(licence)?.context("the new licence key cannot be read back")?;
    println!("Created the licence key {}.", path.display());
    println!("Back it up apart from the database: products trust no other key.");
    print_key(&key);
    Ok(())
}

fn print_key(key: &LicenceKey) {
    println!("key_id:     {}", key.kid());
    println!("public_key: {}", key.public_key_hex());
}

/// Gives the key file at `path` the group of the configuration file, when running as root: the
/// installer makes the configuration readable by the service's group, and the key must be too.
fn share_group_with(path: &Path, config_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if rustix::process::geteuid().as_raw() != 0 {
            return;
        }
        let Ok(config) = std::fs::metadata(config_path) else {
            return;
        };
        if let Err(err) = std::os::unix::fs::chown(path, Some(0), Some(config.gid())) {
            eprintln!(
                "warning: cannot give {} the group of {}: {err}; make it readable by the \
                 service (chgrp), or the server will not start",
                path.display(),
                config_path.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (path, config_path);
}
