//! One Wasm engine and one compiled-component cache shared by the extension
//! managers of every tenant a host serves.
//!
//! Only compiled code is shared. A [`LoadedExtension`] instantiates its
//! component in a fresh [`wasmtime::Store`] for every `init` and every
//! invocation, so no guest memory or state outlives one call, and each tenant
//! gets its own [`crate::actor::WasmExtensionActor`] with its own
//! configuration, host services and tenant binding.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::runtime::{LoadedExtension, WasmRuntime};

/// SHA-256 of a component artifact's bytes.
pub type ArtifactDigest = [u8; 32];

/// The shared Wasm engine and the components it has compiled, by artifact
/// digest.
pub struct ExtensionLoader {
    runtime: WasmRuntime,
    components: Mutex<HashMap<ArtifactDigest, Component>>,
}

impl std::fmt::Debug for ExtensionLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionLoader")
            .field("cached_components", &self.cached_components())
            .finish_non_exhaustive()
    }
}

impl ExtensionLoader {
    /// A loader with a new engine and an empty component cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the Wasm engine cannot be initialized.
    pub fn try_new() -> Result<Self> {
        Ok(Self {
            runtime: WasmRuntime::try_new()?,
            components: Mutex::new(HashMap::new()),
        })
    }

    /// The shared engine.
    #[must_use]
    pub fn runtime(&self) -> &WasmRuntime {
        &self.runtime
    }

    /// How many distinct artifacts this loader has compiled.
    #[must_use]
    pub fn cached_components(&self) -> usize {
        self.components
            .lock()
            .map_or(0, |components| components.len())
    }

    /// Link the component at `wasm_path`, compiling it only when no artifact
    /// with the same digest was compiled before. Returns the artifact digest
    /// with the linked extension.
    ///
    /// # Errors
    ///
    /// Returns an error if the artifact cannot be read, compiled or linked.
    pub fn load(&self, wasm_path: &Path) -> Result<(LoadedExtension, ArtifactDigest)> {
        let bytes = std::fs::read(wasm_path).with_context(|| {
            format!("failed to read WASM component from {}", wasm_path.display())
        })?;
        let digest: ArtifactDigest = Sha256::digest(&bytes).into();
        let cached = self
            .components
            .lock()
            .ok()
            .and_then(|components| components.get(&digest).cloned());
        let component = match cached {
            Some(component) => component,
            None => {
                let component = Component::new(self.runtime.engine(), &bytes)
                    .map_err(anyhow::Error::from)
                    .with_context(|| {
                        format!("failed to load WASM component from {}", wasm_path.display())
                    })?;
                if let Ok(mut components) = self.components.lock() {
                    components
                        .entry(digest)
                        .or_insert_with(|| component.clone());
                }
                component
            }
        };
        Ok((
            LoadedExtension::from_component(&self.runtime, component)?,
            digest,
        ))
    }
}
