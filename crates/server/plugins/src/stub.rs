//! The host of a build without the `runtime` feature: it loads nothing.

use crate::services::Services;
use crate::{Inspection, LoadError, Loaded, Source, Spec};

/// A host that refuses every plugin ([`LoadError::Unsupported`]).
pub struct Host;

impl Host {
    pub fn new(services: Services) -> Result<Host, LoadError> {
        let _ = services;
        Ok(Host)
    }

    pub async fn load(&self, spec: &Spec) -> Result<Loaded, LoadError> {
        let _ = spec;
        Err(LoadError::Unsupported)
    }

    pub async fn inspect(&self, source: &Source) -> Result<Inspection, LoadError> {
        let _ = source;
        Err(LoadError::Unsupported)
    }
}
