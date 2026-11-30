//! In-memory [`SpacesMetadataStore`] for tests and as the placeholder
//! `AppState` dependency in unit-test constructors.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use jid::BareJid;

use super::{SpaceMetadata, SpacesMetadataError, SpacesMetadataStore};
use crate::space_identity::SpaceNode;

/// A Space is identified by its Spaces service and its node together.
type SpaceKey = (BareJid, String);

#[derive(Debug, Default)]
pub struct InMemorySpacesMetadataStore {
    rows: Mutex<HashMap<SpaceKey, SpaceMetadata>>,
}

impl InMemorySpacesMetadataStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn key_of(metadata: &SpaceMetadata) -> SpaceKey {
    (metadata.service_jid(), metadata.space_node.to_string())
}

#[async_trait]
impl SpacesMetadataStore for InMemorySpacesMetadataStore {
    async fn get(&self, space_jid: &BareJid) -> Result<Option<SpaceMetadata>, SpacesMetadataError> {
        let guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        Ok(guard
            .values()
            .find(|row| &row.space_jid == space_jid)
            .cloned())
    }

    async fn get_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<Option<SpaceMetadata>, SpacesMetadataError> {
        let guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        Ok(guard
            .get(&(service_jid.clone(), space_node.to_string()))
            .cloned())
    }

    async fn upsert(&self, metadata: &SpaceMetadata) -> Result<(), SpacesMetadataError> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        // Preserve created_at on an existing row so callers can supply
        // it freely on `upsert`; the trait contract says created_at is
        // assigned at first insert.
        let key = key_of(metadata);
        let created_at = guard
            .get(&key)
            .map_or(metadata.created_at, |existing| existing.created_at);
        guard.insert(
            key,
            SpaceMetadata {
                created_at,
                ..metadata.clone()
            },
        );
        Ok(())
    }

    async fn delete(&self, space_jid: &BareJid) -> Result<bool, SpacesMetadataError> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        let key = guard
            .iter()
            .find_map(|(key, row)| (&row.space_jid == space_jid).then(|| key.clone()));
        Ok(key.and_then(|key| guard.remove(&key)).is_some())
    }

    async fn delete_by_node(
        &self,
        service_jid: &BareJid,
        space_node: &SpaceNode,
    ) -> Result<bool, SpacesMetadataError> {
        let mut guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        Ok(guard
            .remove(&(service_jid.clone(), space_node.to_string()))
            .is_some())
    }

    async fn list(&self, service_jid: &BareJid) -> Result<Vec<SpaceMetadata>, SpacesMetadataError> {
        let guard = self
            .rows
            .lock()
            .map_err(|error| SpacesMetadataError::Storage(error.to_string()))?;
        let mut rows: Vec<SpaceMetadata> = guard
            .iter()
            .filter(|((service, _), _)| service == service_jid)
            .map(|(_, row)| row.clone())
            .collect();
        rows.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.space_node.cmp(&b.space_node))
        });
        Ok(rows)
    }
}
