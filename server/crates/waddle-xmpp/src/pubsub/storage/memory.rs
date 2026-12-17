use crate::xep::xep0402::PEP_NODE;
use async_trait::async_trait;
use jid::{BareJid, Jid};
use waddle_xmpp_core::pubsub::{Affiliation, SubId, Subscription, SubscriptionState};

use crate::pubsub::node::{AccessModel, NodeConfig};
use crate::pubsub::stanzas::PubSubItem;
use crate::XmppError;

use super::{
    ExpiredItem, PubSubNode, PubSubStorage, PublicationError, PublicationFingerprint,
    PublicationNode, PublicationVersion, PublishResult, StoredItem, VersionedPublishResult,
};

/// In-memory implementation of PubSub storage.
///
/// Uses DashMap for thread-safe concurrent access. Suitable for development
/// and single-node deployments. For production multi-node setups, consider
/// a database-backed implementation.
pub struct InMemoryPubSubStorage {
    /// (owner_bare_jid, node_name) -> PubSubNode
    nodes: dashmap::DashMap<(String, String), PubSubNode>,
    /// Projection watermarks outlive the item and node's deletion.
    publications: dashmap::DashMap<(String, String), (PublicationVersion, PublicationFingerprint)>,
    /// (owner_bare_jid, node_name) -> Vec<StoredItem>
    items: dashmap::DashMap<(String, String), Vec<StoredItem>>,
    /// (owner_bare_jid, node_name, subid) -> Subscription
    subscriptions: dashmap::DashMap<(String, String, String), Subscription>,
    /// (owner_bare_jid, node_name, entity_bare_jid) -> Affiliation
    affiliations: dashmap::DashMap<(String, String, String), Affiliation>,
    /// (owner_bare_jid, node_name) of nodes the owner explicitly configured.
    owner_configured: dashmap::DashSet<(String, String)>,
}

impl Default for InMemoryPubSubStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryPubSubStorage {
    pub fn new() -> Self {
        Self {
            nodes: dashmap::DashMap::new(),
            publications: dashmap::DashMap::new(),
            items: dashmap::DashMap::new(),
            subscriptions: dashmap::DashMap::new(),
            affiliations: dashmap::DashMap::new(),
            owner_configured: dashmap::DashSet::new(),
        }
    }

    fn key(owner: &BareJid, node_name: &str) -> (String, String) {
        (owner.to_string(), node_name.to_string())
    }

    #[cfg(test)]
    pub(super) fn publication_for_test(
        &self,
        service: &BareJid,
        node: &PublicationNode,
    ) -> Option<(PublicationVersion, PublicationFingerprint)> {
        self.publications
            .get(&Self::key(service, node.as_str()))
            .map(|entry| *entry.value())
    }

    fn generate_item_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

#[async_trait]
impl PubSubStorage for InMemoryPubSubStorage {
    async fn get_or_create_node(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<(PubSubNode, bool), XmppError> {
        let key = Self::key(owner, node_name);

        if let Some(node) = self.nodes.get(&key) {
            return Ok((node.clone(), false));
        }

        let node = PubSubNode::new_pep(owner.clone(), node_name.to_string());
        self.nodes.insert(key.clone(), node.clone());
        self.items.insert(key, Vec::new());

        Ok((node, true))
    }

    async fn get_node(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<Option<PubSubNode>, XmppError> {
        let key = Self::key(owner, node_name);
        Ok(self.nodes.get(&key).map(|n| n.clone()))
    }

    async fn delete_node(&self, owner: &BareJid, node_name: &str) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);

        let node_existed = self.nodes.remove(&key).is_some();
        self.items.remove(&key);
        self.owner_configured.remove(&key);

        Ok(node_existed)
    }

    async fn publish_item(
        &self,
        owner: &BareJid,
        node_name: &str,
        item: &PubSubItem,
        publisher: Option<&BareJid>,
        auto_create: bool,
    ) -> Result<PublishResult, XmppError> {
        let key = Self::key(owner, node_name);

        let (node, node_created) = if let Some(node) = self.nodes.get(&key) {
            (node.clone(), false)
        } else if auto_create {
            let node = PubSubNode::new_pep(owner.clone(), node_name.to_string());
            self.nodes.insert(key.clone(), node.clone());
            self.items.insert(key.clone(), Vec::new());
            (node, true)
        } else {
            return Err(XmppError::item_not_found(Some(format!(
                "Node '{}' does not exist",
                node_name
            ))));
        };

        let item_id = item.id.clone().unwrap_or_else(Self::generate_item_id);

        let stored_item = StoredItem {
            id: item_id.clone(),
            payload_xml: item.payload.as_ref().map(String::from),
            publisher: publisher.cloned(),
            published_at: chrono::Utc::now(),
        };

        let mut items = self.items.entry(key).or_default();

        if let Some(pos) = items.iter().position(|i| i.id == item_id) {
            items[pos] = stored_item;
        } else {
            items.push(stored_item);
        }

        let max_items = node.config.max_items as usize;
        let mut evicted_item_ids = Vec::new();
        if max_items > 0 && items.len() > max_items {
            let excess = items.len() - max_items;
            evicted_item_ids.extend(items.drain(0..excess).map(|item| item.id));
        }

        Ok(PublishResult {
            item_id,
            node_created,
            evicted_item_ids,
        })
    }

    async fn publish_item_if_missing_or_publisher(
        &self,
        owner: &BareJid,
        node_name: &str,
        item: &PubSubItem,
        publisher: &BareJid,
        auto_create: bool,
    ) -> Result<PublishResult, XmppError> {
        let key = Self::key(owner, node_name);

        let (node, node_created) = if let Some(node) = self.nodes.get(&key) {
            (node.clone(), false)
        } else if auto_create {
            let node = PubSubNode::new_pep(owner.clone(), node_name.to_string());
            self.nodes.insert(key.clone(), node.clone());
            self.items.insert(key.clone(), Vec::new());
            (node, true)
        } else {
            return Err(XmppError::item_not_found(Some(format!(
                "Node '{}' does not exist",
                node_name
            ))));
        };

        let item_id = item.id.clone().unwrap_or_else(Self::generate_item_id);
        let stored_item = StoredItem {
            id: item_id.clone(),
            payload_xml: item.payload.as_ref().map(String::from),
            publisher: Some(publisher.clone()),
            published_at: chrono::Utc::now(),
        };

        let mut items = self.items.entry(key).or_default();
        if let Some(pos) = items.iter().position(|i| i.id == item_id) {
            if items[pos].publisher.as_ref() != Some(publisher) {
                return Err(XmppError::forbidden(Some(
                    "PubSub item belongs to a different publisher".to_string(),
                )));
            }
            items[pos] = stored_item;
        } else {
            items.push(stored_item);
        }

        let max_items = node.config.max_items as usize;
        let mut evicted_item_ids = Vec::new();
        if max_items > 0 && items.len() > max_items {
            let excess = items.len() - max_items;
            evicted_item_ids.extend(items.drain(0..excess).map(|item| item.id));
        }

        Ok(PublishResult {
            item_id,
            node_created,
            evicted_item_ids,
        })
    }

    async fn publish_push_item_versioned(
        &self,
        service: &BareJid,
        publisher: &BareJid,
        node: &PublicationNode,
        item: &PubSubItem,
        version: PublicationVersion,
    ) -> Result<VersionedPublishResult, PublicationError> {
        let fingerprint = PublicationFingerprint::of(item, publisher)?;
        let key = Self::key(service, node.as_str());
        // The existing item guard also serializes retract/purge/eviction. The
        // separate watermark survives their removal of items or the node.
        let mut items = self.items.entry(key.clone()).or_default();
        let config = self
            .nodes
            .get(&key)
            .map(|node| node.config.clone())
            .ok_or_else(|| {
                XmppError::item_not_found(Some("Push backing node does not exist".to_owned()))
            })?;
        let mut approved = item.clone();
        approved.publisher = Some(publisher.clone());
        if let Some(previous) = self.publications.get(&key) {
            if previous.0.revision() > version.revision() {
                return Ok(VersionedPublishResult::Superseded);
            }
            if previous.0.revision() == version.revision() {
                return if previous.0 == version && previous.1 == fingerprint {
                    Ok(VersionedPublishResult::AlreadyApplied)
                } else {
                    Err(PublicationError::IntegrityConflict)
                };
            }
        }
        let item_id = approved
            .id
            .clone()
            .ok_or(PublicationError::InvalidPublication)?;
        let stored = StoredItem {
            id: item_id.clone(),
            payload_xml: approved.payload.as_ref().map(String::from),
            publisher: Some(publisher.clone()),
            published_at: chrono::Utc::now(),
        };
        if let Some(position) = items.iter().position(|stored| stored.id == item_id) {
            items.remove(position);
        }
        items.push(stored);
        let mut evicted_item_ids = Vec::new();
        let max_items = config.max_items as usize;
        if max_items > 0 && items.len() > max_items {
            let excess = items.len() - max_items;
            evicted_item_ids.extend(items.drain(0..excess).map(|item| item.id));
        }
        self.publications.insert(key, (version, fingerprint));
        Ok(VersionedPublishResult::Applied(PublishResult {
            item_id,
            node_created: false,
            evicted_item_ids,
        }))
    }

    async fn get_items(
        &self,
        owner: &BareJid,
        node_name: &str,
        max_items: Option<u32>,
        item_ids: &[String],
    ) -> Result<Vec<StoredItem>, XmppError> {
        let key = Self::key(owner, node_name);

        let items = match self.items.get(&key) {
            Some(items) => items,
            None => return Ok(Vec::new()),
        };

        let filtered: Vec<StoredItem> = if item_ids.is_empty() {
            items.clone()
        } else {
            items
                .iter()
                .filter(|i| item_ids.contains(&i.id))
                .cloned()
                .collect()
        };

        let result = if let Some(max) = max_items {
            let max = max as usize;
            if filtered.len() > max {
                filtered[filtered.len() - max..].to_vec()
            } else {
                filtered
            }
        } else {
            filtered
        };

        Ok(result)
    }

    async fn retract_item(
        &self,
        owner: &BareJid,
        node_name: &str,
        item_id: &str,
    ) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);

        let mut items = match self.items.get_mut(&key) {
            Some(items) => items,
            None => return Ok(false),
        };

        let original_len = items.len();
        items.retain(|i| i.id != item_id);

        Ok(items.len() < original_len)
    }

    async fn retract_item_if_publisher(
        &self,
        owner: &BareJid,
        node_name: &str,
        item_id: &str,
        publisher: &BareJid,
    ) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);
        let Some(mut items) = self.items.get_mut(&key) else {
            return Ok(false);
        };
        let Some(index) = items.iter().position(|item| item.id == item_id) else {
            return Ok(false);
        };
        if items[index].publisher.as_ref() != Some(publisher) {
            return Err(XmppError::forbidden(None));
        }
        items.remove(index);
        Ok(true)
    }

    async fn retract_item_if_unchanged(
        &self,
        owner: &BareJid,
        node_name: &str,
        read: &StoredItem,
    ) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);
        let Some(mut items) = self.items.get_mut(&key) else {
            return Ok(false);
        };
        let Some(index) = items.iter().position(|item| {
            item.id == read.id
                && item.publisher == read.publisher
                && item.payload_xml == read.payload_xml
        }) else {
            return Ok(false);
        };
        items.remove(index);
        Ok(true)
    }

    async fn publish_item_if_unchanged(
        &self,
        owner: &BareJid,
        node_name: &str,
        read: &StoredItem,
        item: &PubSubItem,
    ) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);
        let Some(mut items) = self.items.get_mut(&key) else {
            return Ok(false);
        };
        let Some(stored) = items.iter_mut().find(|stored| {
            stored.id == read.id
                && stored.publisher == read.publisher
                && stored.payload_xml == read.payload_xml
        }) else {
            return Ok(false);
        };
        stored.payload_xml = item.payload.as_ref().map(String::from);
        Ok(true)
    }

    async fn purge_expired_items(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<ExpiredItem>, XmppError> {
        let mut expired = Vec::new();
        for node in self.nodes.iter() {
            let Some(secs) = node.config.item_expire else {
                continue;
            };
            let key = Self::key(&node.owner, &node.node_name);
            let Some(mut items) = self.items.get_mut(&key) else {
                continue;
            };
            let cutoff = now - chrono::Duration::seconds(i64::from(secs));
            items.retain(|item| {
                let keep = item.published_at > cutoff;
                if !keep {
                    expired.push(ExpiredItem {
                        owner: node.owner.clone(),
                        node_name: node.node_name.clone(),
                        item_id: item.id.clone(),
                    });
                }
                keep
            });
        }
        Ok(expired)
    }

    async fn list_nodes(&self, owner: &BareJid) -> Result<Vec<String>, XmppError> {
        let owner_str = owner.to_string();
        let nodes: Vec<String> = self
            .nodes
            .iter()
            .filter(|entry| entry.key().0 == owner_str)
            .map(|entry| entry.value().node_name.clone())
            .collect();

        Ok(nodes)
    }

    async fn find_node_for_item(
        &self,
        owner: &BareJid,
        item_id: &str,
    ) -> Result<Option<PubSubNode>, XmppError> {
        let owner_str = owner.to_string();
        for entry in self.nodes.iter() {
            if entry.key().0 != owner_str {
                continue;
            }
            let key = entry.key().clone();
            let node = entry.value().clone();
            if let Some(items) = self.items.get(&key) {
                if items.iter().any(|i| i.id == item_id) {
                    return Ok(Some(node));
                }
            }
        }
        Ok(None)
    }

    async fn list_node_names_for_item(
        &self,
        owner: &BareJid,
        item_id: &str,
    ) -> Result<Vec<String>, XmppError> {
        let owner_str = owner.to_string();
        let mut names = Vec::new();
        for entry in self.nodes.iter() {
            if entry.key().0 != owner_str {
                continue;
            }
            let key = entry.key().clone();
            if let Some(items) = self.items.get(&key) {
                if items.iter().any(|i| i.id == item_id) {
                    names.push(entry.value().node_name.clone());
                }
            }
        }
        Ok(names)
    }

    async fn update_node_config(
        &self,
        owner: &BareJid,
        node_name: &str,
        config: &NodeConfig,
    ) -> Result<(), XmppError> {
        let key = Self::key(owner, node_name);

        let mut node = self.nodes.get_mut(&key).ok_or_else(|| {
            XmppError::item_not_found(Some(format!("Node '{}' does not exist", node_name)))
        })?;

        node.config = if node_name == PEP_NODE {
            config.clone().normalize_xep0402_bookmarks()
        } else {
            config.clone()
        };

        Ok(())
    }

    async fn mark_owner_configured(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<(), XmppError> {
        self.owner_configured.insert(Self::key(owner, node_name));
        Ok(())
    }

    async fn repair_legacy_avatar_node(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<bool, XmppError> {
        let key = Self::key(owner, node_name);
        let Some(mut node) = self.nodes.get_mut(&key) else {
            return Ok(false);
        };
        if node.config.access_model != AccessModel::Presence || self.owner_configured.contains(&key)
        {
            return Ok(false);
        }
        node.config.access_model = AccessModel::Open;
        Ok(true)
    }

    async fn is_owner_configured(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<bool, XmppError> {
        Ok(self.owner_configured.contains(&Self::key(owner, node_name)))
    }

    async fn purge_node(&self, owner: &BareJid, node_name: &str) -> Result<u64, XmppError> {
        let key = Self::key(owner, node_name);
        let removed = match self.items.get_mut(&key) {
            Some(mut items) => {
                let n = items.len() as u64;
                items.clear();
                n
            }
            None => 0,
        };
        Ok(removed)
    }

    async fn subscribe(
        &self,
        owner: &BareJid,
        node_name: &str,
        subscriber: &Jid,
    ) -> Result<Subscription, XmppError> {
        let subid = SubId::generate();
        let sub = Subscription {
            subid: subid.clone(),
            subscriber: subscriber.clone(),
            state: SubscriptionState::Subscribed,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        let key = (
            owner.to_string(),
            node_name.to_string(),
            subid.as_str().to_string(),
        );
        self.subscriptions.insert(key, sub.clone());
        Ok(sub)
    }

    async fn unsubscribe(
        &self,
        owner: &BareJid,
        node_name: &str,
        subscriber: &Jid,
        subid: Option<&SubId>,
    ) -> Result<bool, XmppError> {
        let owner_str = owner.to_string();
        let node_str = node_name.to_string();
        let subscriber_str = subscriber.to_string();

        if let Some(subid) = subid {
            let key = (owner_str, node_str, subid.as_str().to_string());
            return Ok(self
                .subscriptions
                .remove_if(&key, |_, sub| sub.subscriber.to_string() == subscriber_str)
                .is_some());
        }

        let mut victim = None;
        for entry in self.subscriptions.iter() {
            let (k_owner, k_node, _) = entry.key();
            if k_owner == &owner_str
                && k_node == &node_str
                && entry.value().subscriber.to_string() == subscriber_str
            {
                victim = Some(entry.key().clone());
                break;
            }
        }
        Ok(victim.and_then(|k| self.subscriptions.remove(&k)).is_some())
    }

    async fn list_node_subscriptions(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<Vec<Subscription>, XmppError> {
        let owner_str = owner.to_string();
        let node_str = node_name.to_string();
        Ok(self
            .subscriptions
            .iter()
            .filter(|e| e.key().0 == owner_str && e.key().1 == node_str)
            .map(|e| e.value().clone())
            .collect())
    }

    async fn list_subscriber_subscriptions(
        &self,
        owner: &BareJid,
        subscriber: &Jid,
    ) -> Result<Vec<(String, Subscription)>, XmppError> {
        let owner_str = owner.to_string();
        let subscriber_str = subscriber.to_string();
        Ok(self
            .subscriptions
            .iter()
            .filter(|e| {
                e.key().0 == owner_str && e.value().subscriber.to_string() == subscriber_str
            })
            .map(|e| (e.key().1.clone(), e.value().clone()))
            .collect())
    }

    async fn get_subscription(
        &self,
        owner: &BareJid,
        node_name: &str,
        subid: &SubId,
    ) -> Result<Option<Subscription>, XmppError> {
        let key = (
            owner.to_string(),
            node_name.to_string(),
            subid.as_str().to_string(),
        );
        Ok(self.subscriptions.get(&key).map(|v| v.clone()))
    }

    async fn list_deliverable_subscribers(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<Vec<Subscription>, XmppError> {
        let owner_str = owner.to_string();
        let node_str = node_name.to_string();
        let mut out = Vec::new();
        for entry in self.subscriptions.iter() {
            if entry.key().0 != owner_str || entry.key().1 != node_str {
                continue;
            }
            let sub = entry.value();
            if sub.state != SubscriptionState::Subscribed {
                continue;
            }
            let entity_bare = sub.subscriber.to_bare();
            let aff_key = (owner_str.clone(), node_str.clone(), entity_bare.to_string());
            let outcast = self
                .affiliations
                .get(&aff_key)
                .map(|v| v.is_outcast())
                .unwrap_or(false);
            if outcast {
                continue;
            }
            out.push(sub.clone());
        }
        Ok(out)
    }

    async fn set_affiliation(
        &self,
        owner: &BareJid,
        node_name: &str,
        entity: &BareJid,
        affiliation: Affiliation,
    ) -> Result<Affiliation, XmppError> {
        let key = (owner.to_string(), node_name.to_string(), entity.to_string());
        if affiliation == Affiliation::None {
            return Ok(self
                .affiliations
                .remove(&key)
                .map(|(_, v)| v)
                .unwrap_or(Affiliation::None));
        }
        let prev = self.affiliations.insert(key, affiliation);
        Ok(prev.unwrap_or(Affiliation::None))
    }

    async fn set_affiliation_unless_outcast(
        &self,
        owner: &BareJid,
        node_name: &str,
        entity: &BareJid,
        affiliation: Affiliation,
    ) -> Result<bool, XmppError> {
        let key = (owner.to_string(), node_name.to_string(), entity.to_string());
        // The entry holds the map shard's lock until it is dropped, so the
        // check and the write are one step.
        match self.affiliations.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(entry)
                if *entry.get() == Affiliation::Outcast =>
            {
                Ok(false)
            }
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                if affiliation == Affiliation::None {
                    entry.remove();
                } else {
                    entry.insert(affiliation);
                }
                Ok(true)
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                if affiliation != Affiliation::None {
                    entry.insert(affiliation);
                }
                Ok(true)
            }
        }
    }

    async fn affiliation(
        &self,
        owner: &BareJid,
        node_name: &str,
        entity: &BareJid,
    ) -> Result<Affiliation, XmppError> {
        let key = (owner.to_string(), node_name.to_string(), entity.to_string());
        Ok(self
            .affiliations
            .get(&key)
            .map(|v| *v)
            .unwrap_or(Affiliation::None))
    }

    async fn list_node_affiliations(
        &self,
        owner: &BareJid,
        node_name: &str,
    ) -> Result<Vec<(BareJid, Affiliation)>, XmppError> {
        let owner_str = owner.to_string();
        let node_str = node_name.to_string();
        let mut out = Vec::new();
        for entry in self.affiliations.iter() {
            if entry.key().0 == owner_str && entry.key().1 == node_str {
                let entity = entry
                    .key()
                    .2
                    .parse::<BareJid>()
                    .map_err(|e| XmppError::internal(e.to_string()))?;
                out.push((entity, *entry.value()));
            }
        }
        Ok(out)
    }

    async fn list_entity_affiliations(
        &self,
        owner: &BareJid,
        entity: &BareJid,
    ) -> Result<Vec<(String, Affiliation)>, XmppError> {
        let owner_str = owner.to_string();
        let entity_str = entity.to_string();
        Ok(self
            .affiliations
            .iter()
            .filter(|e| e.key().0 == owner_str && e.key().2 == entity_str)
            .map(|e| (e.key().1.clone(), *e.value()))
            .collect())
    }
}
